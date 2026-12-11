use std::collections::{HashSet, VecDeque};
use std::env;
use std::error::Error;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::ioctl_fionbio;
use wl_clipboard_rs::copy::{MimeType, Options, Source};
use wl_clipboard_rs::paste::{Error as ClipboardError, Seat};
use wl_clipboard_rs::watch::{ClipboardEvent, ClipboardType, Watcher};

const MAX_ENTRIES: usize = 50;
const MAX_ENTRY_BYTES: usize = 16 * 1024 * 1024;
const MAX_HISTORY_BYTES: usize = 64 * 1024 * 1024;
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(2);
const CLEAR_HISTORY: &str = "Wyczyść historię";

#[derive(Clone, PartialEq, Eq)]
enum Format {
    Text,
    Image(String),
}

struct Entry {
    id: u64,
    format: Format,
    data: Vec<u8>,
    preview: String,
}

#[derive(Default)]
struct History {
    entries: VecDeque<Entry>,
    next_id: u64,
    bytes: usize,
    generation: u64,
}

impl History {
    fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
        self.generation += 1;
    }

    fn record(&mut self, format: Format, data: Vec<u8>, preview: String) {
        if let Some(position) = self
            .entries
            .iter()
            .position(|entry| entry.format == format && entry.data == data)
        {
            let entry = self.entries.remove(position).unwrap();
            self.entries.push_front(entry);
            return;
        }

        self.next_id += 1;
        self.bytes += data.len();
        self.entries.push_front(Entry {
            id: self.next_id,
            format,
            data,
            preview,
        });
        while self.entries.len() > MAX_ENTRIES || self.bytes > MAX_HISTORY_BYTES {
            self.bytes -= self.entries.pop_back().unwrap().data.len();
        }
    }
}

fn preferred_type(types: &[String]) -> Option<(&str, Format)> {
    if types.iter().any(|kind| {
        kind.eq_ignore_ascii_case("x-kde-passwordManagerHint")
            || kind.eq_ignore_ascii_case("application/x-kde-passwordManagerHint")
    }) {
        return None;
    }
    let image = types
        .iter()
        .find(|kind| kind.as_str() == "image/png")
        .or_else(|| {
            types.iter().find(|kind| {
                kind.starts_with("image/")
                    && kind.len() > "image/".len()
                    && kind.len() <= 64
                    && kind
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"/.+-".contains(&byte))
            })
        });
    if let Some(kind) = image {
        return Some((kind, Format::Image(kind.clone())));
    }

    [
        "text/plain;charset=utf-8",
        "text/plain; charset=utf-8",
        "UTF8_STRING",
        "text/plain",
    ]
    .iter()
    .find_map(|preferred| {
        types
            .iter()
            .find(|kind| kind.eq_ignore_ascii_case(preferred))
    })
    .map(|kind| (kind.as_str(), Format::Text))
}

fn receive(mut pipe: impl Read + AsFd) -> io::Result<Vec<u8>> {
    ioctl_fionbio(&pipe, true)?;
    let deadline = Instant::now() + TRANSFER_TIMEOUT;
    let mut data = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err(io::ErrorKind::TimedOut.into());
        };
        let timeout = Timespec {
            tv_sec: remaining.as_secs() as _,
            tv_nsec: remaining.subsec_nanos().into(),
        };
        let mut fds = [PollFd::new(&pipe, PollFlags::IN)];
        match poll(&mut fds, Some(&timeout)) {
            Ok(0) => return Err(io::ErrorKind::TimedOut.into()),
            Err(rustix::io::Errno::INTR) => continue,
            result => {
                result?;
            }
        }

        let count = match pipe.read(&mut buffer) {
            Ok(count) => count,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(error) => return Err(error),
        };
        if count == 0 {
            return Ok(data);
        }
        if data.len() + count > MAX_ENTRY_BYTES {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        data.extend_from_slice(&buffer[..count]);
    }
}

fn preview(format: &Format, data: &[u8]) -> Option<String> {
    match format {
        Format::Text => {
            let text = std::str::from_utf8(data).ok()?;
            let mut chars = text
                .split_whitespace()
                .flat_map(|word| word.chars().chain(std::iter::once(' ')))
                .filter(|ch| !ch.is_control());
            let mut label: String = chars.by_ref().take(100).collect();
            label.truncate(label.trim_end().len());
            if label.is_empty() {
                return Some(format!("Białe znaki · {} B", data.len()));
            }
            if chars.next().is_some() {
                label.push('…');
            }
            Some(label)
        }
        Format::Image(kind) => {
            let subtype = kind.trim_start_matches("image/").to_uppercase();
            Some(format!(
                "Obraz {subtype} · {} KiB",
                data.len().div_ceil(1024)
            ))
        }
    }
}

fn socket_path() -> io::Result<PathBuf> {
    let runtime =
        env::var_os("XDG_RUNTIME_DIR").ok_or_else(|| io::Error::other("brak XDG_RUNTIME_DIR"))?;
    Ok(PathBuf::from(runtime).join("mango-clipboard/clipboard.sock"))
}

fn reply(stream: UnixStream, history: &Mutex<History>) -> Result<(), Box<dyn Error>> {
    stream.set_read_timeout(Some(TRANSFER_TIMEOUT))?;
    stream.set_write_timeout(Some(TRANSFER_TIMEOUT))?;
    let mut stream = BufReader::new(stream);
    let mut request = String::new();
    stream.by_ref().take(64).read_line(&mut request)?;
    let stream = stream.get_mut();
    if request == "list\n" {
        let labels: String = history
            .lock()
            .unwrap()
            .entries
            .iter()
            .map(|entry| format!("{}\t{}\n", entry.id, entry.preview))
            .collect();
        stream.write_all(labels.as_bytes())?;
    } else if request == "clear\n" {
        history.lock().unwrap().clear();
        stream.write_all(b"ok\n")?;
    } else if let Some(id) = request
        .strip_prefix("copy ")
        .and_then(|id| id.trim_end().parse::<u64>().ok())
    {
        let item = history
            .lock()
            .unwrap()
            .entries
            .iter()
            .find(|entry| entry.id == id)
            .map(|entry| (entry.format.clone(), entry.data.clone()));
        let Some((format, data)) = item else {
            stream.write_all(b"missing\n")?;
            return Ok(());
        };
        let mime = match format {
            Format::Text => MimeType::Text,
            Format::Image(mime) => MimeType::Specific(mime),
        };
        Options::new().copy(Source::Bytes(data.into_boxed_slice()), mime)?;
        stream.write_all(b"ok\n")?;
    }
    Ok(())
}

fn daemon() -> Result<(), Box<dyn Error>> {
    let mut watcher = Watcher::new(ClipboardType::Regular, Seat::Unspecified)?;
    let listener = UnixListener::bind(socket_path()?)?;
    let history = Arc::new(Mutex::new(History::default()));
    let shared = Arc::clone(&history);
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            if let Err(error) = reply(stream, &shared) {
                eprintln!("mango-clipboard: {error}");
            }
        }
    });

    while let Some(event) = watcher.next_event()? {
        let ClipboardEvent::Changed {
            mime_types,
            mut offer,
            ..
        } = event
        else {
            continue;
        };
        let Some((mime, format)) = preferred_type(&mime_types) else {
            continue;
        };
        let generation = history.lock().unwrap().generation;
        let pipe = match offer.receive(mime) {
            Ok(pipe) => pipe,
            Err(ClipboardError::PipeCreation(error)) => {
                eprintln!("mango-clipboard: nie udało się utworzyć potoku transferu: {error}");
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        let Ok(data) = receive(pipe) else {
            continue;
        };
        if !data.is_empty()
            && let Some(label) = preview(&format, &data)
        {
            let mut history = history.lock().unwrap();
            // A transfer already in progress must not refill a cleared history.
            if history.generation == generation {
                history.record(format, data, label);
            }
        }
    }
    Err(io::Error::other("obserwacja schowka została przerwana").into())
}

fn request(message: &str) -> io::Result<String> {
    let mut connection = UnixStream::connect(socket_path()?)?;
    connection.set_read_timeout(Some(TRANSFER_TIMEOUT))?;
    connection.set_write_timeout(Some(TRANSFER_TIMEOUT))?;
    connection.write_all(message.as_bytes())?;
    io::read_to_string(connection)
}

fn menu() -> Result<(), Box<dyn Error>> {
    let list = request("list\n")?;
    let mut seen = HashSet::from([CLEAR_HISTORY.to_owned()]);
    let rows: Vec<_> = list
        .lines()
        .filter_map(|line| {
            let (id, label) = line.split_once('\t')?;
            let mut unique = label.to_owned();
            let mut suffix = 2;
            while !seen.insert(unique.clone()) {
                unique = format!("{label} · {suffix}");
                suffix += 1;
            }
            Some((unique, id))
        })
        .collect();

    let launcher = env::current_exe()?.with_file_name("fzf-ultra");
    let mut child = Command::new(launcher)
        .args(["--dmenu", "--placeholder", "Historia schowka…"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().unwrap();
    let written = if rows.is_empty() {
        writeln!(input, "Schowek nie ma jeszcze historii")
    } else {
        rows.iter()
            .try_for_each(|(label, _)| writeln!(input, "{label}"))
            .and_then(|()| writeln!(input, "{CLEAR_HISTORY}"))
    };
    drop(input);
    let selected = child.wait_with_output()?;
    if selected.status.code() == Some(1) {
        return Ok(());
    }
    written?;
    if !selected.status.success() {
        return Err(io::Error::other("nie udało się otworzyć menu schowka").into());
    }
    let selected = std::str::from_utf8(&selected.stdout)?.trim_end_matches('\n');
    if selected == CLEAR_HISTORY && !rows.is_empty() {
        if request("clear\n")? != "ok\n" {
            return Err(io::Error::other("nie udało się wyczyścić historii schowka").into());
        }
    } else if let Some((_, id)) = rows.iter().find(|(label, _)| label == selected)
        && request(&format!("copy {id}\n"))? != "ok\n"
    {
        return Err(io::Error::other("nie udało się przywrócić pozycji ze schowka").into());
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    match env::args().nth(1).as_deref() {
        Some("daemon") => daemon(),
        Some("menu") | None => menu(),
        _ => Err(io::Error::other("użycie: mango-clipboard [menu|daemon]").into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_transient_read_errors_and_receives_data_until_eof() {
        struct InterruptedReader(UnixStream, std::array::IntoIter<io::ErrorKind, 2>);

        impl AsFd for InterruptedReader {
            fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
                self.0.as_fd()
            }
        }

        impl Read for InterruptedReader {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                if let Some(error) = self.1.next() {
                    return Err(error.into());
                }
                self.0.read(buffer)
            }
        }

        let (reader, mut writer) = UnixStream::pair().unwrap();
        writer.write_all(b"synthetic clipboard entry").unwrap();
        drop(writer);
        let reader = InterruptedReader(
            reader,
            [io::ErrorKind::WouldBlock, io::ErrorKind::Interrupted].into_iter(),
        );

        assert_eq!(receive(reader).unwrap(), b"synthetic clipboard entry");
    }

    #[test]
    fn times_out_if_the_writer_stalls_after_sending_data() {
        let (reader, mut writer) = UnixStream::pair().unwrap();
        writer.write_all(b"partial entry").unwrap();

        assert_eq!(receive(reader).unwrap_err().kind(), io::ErrorKind::TimedOut);
        drop(writer);
    }

    #[test]
    fn accepts_the_size_limit_and_rejects_an_extra_byte() {
        for size in [MAX_ENTRY_BYTES, MAX_ENTRY_BYTES + 1] {
            let (reader, mut writer) = UnixStream::pair().unwrap();
            let writing = thread::spawn(move || writer.write_all(&vec![0x5a; size]));
            let result = receive(reader);
            writing.join().unwrap().unwrap();
            if size == MAX_ENTRY_BYTES {
                assert_eq!(result.unwrap().len(), size);
            } else {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::FileTooLarge);
            }
        }
    }
}
