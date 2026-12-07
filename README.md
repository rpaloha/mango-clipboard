# Mango Clipboard

A Rust clipboard history for MangoWM on Wayland. The history supports plain text and images and uses `fzf-ultra` as its menu.

## Install

Build with Cargo and place the binary alongside `fzf-ultra` in `~/.local/bin`. The included systemd user unit starts the history with the graphical session.

```sh
cargo build --locked --release
mkdir -p ~/.local/bin ~/.config/systemd/user
install -m 755 target/release/mango-clipboard ~/.local/bin/mango-clipboard
install -m 644 mango-clipboard.service ~/.config/systemd/user/mango-clipboard.service
systemctl --user daemon-reload
systemctl --user enable --now mango-clipboard.service
```

Add the following binding to your MangoWM configuration. Replace `/home/USER` with your home directory and reload the configuration.

```ini
bind=SUPER,v,spawn,/home/USER/.local/bin/mango-clipboard menu
```

## Use

Press **Super+V**, choose an entry, and press **Enter** to put it back on the clipboard. Paste with the usual shortcut in your application. **Wyczyść historię** clears the list and keeps the current clipboard selection.

The service keeps up to 50 entries in memory, with a 16 MiB limit per entry and a 64 MiB total limit. History ends when the service stops. Clipboard items marked as sensitive by their source application are skipped.
