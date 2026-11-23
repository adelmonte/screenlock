# screenlock

A minimal Wayland screen locker written in Rust. It locks the session with
`ext-session-lock-v1`, draws its own frames into shared-memory buffers (no GUI
toolkit), and authenticates through PAM.

- Clock and date, with optional sub-second clocks redrawn on every display frame
- A password field with no visible characters: just a caret on an underline
- Idle hiding of the form and pointer, and starting hidden
- Fractional scaling, multiple monitors and hotplug
- `lock-command` / `unlock-command` hooks

## Install

```sh
cd dist/arch && makepkg -si
```

This installs `/usr/bin/screenlock` and the PAM service `/etc/pam.d/screenlock`.
Without that file screenlock falls back to the `login` PAM service.

## Usage

```
screenlock [-c FILE] [-d]
  -c, --config <FILE>  Load this config instead of ~/.config/screenlock/config.toml
  -d, --daemonize      Detach, returning only once the screen is locked
```

`-d` is meant for idle daemons and lid switches, so suspend never starts before
the screen is covered:

```sh
swayidle -w before-sleep 'pgrep -x screenlock >/dev/null || screenlock -d'
```

Sending `SIGUSR1` or `SIGTERM` unlocks. Set `SCREENLOCK_DEBUG=1` for logs.

## Configuration

See [`config.example.toml`](config.example.toml). A missing or broken config
never prevents locking: invalid values are reported and replaced by defaults.

## Keys

| Key | Action |
| --- | --- |
| Enter | Submit (ignored while the field is empty) |
| Backspace | Delete one character |
| Ctrl+Backspace, Ctrl+U, Escape | Clear the field |
