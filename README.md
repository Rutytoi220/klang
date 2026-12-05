# klang

> Keyboard-first terminal audio recognition &amp; music intelligence.

`klang` listens to your desktop output and microphone at the same time, fingerprints
the audio locally, and can fall back to Shazam, MusicBrainz, and LRCLIB for
metadata and synced lyrics. It is built for a fast keyboard-only workflow.

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/Rutytoi220/klang/main/install.sh | sh
```

The installer detects Linux `x86_64`/`aarch64`, downloads the latest release from
GitHub, and installs to `~/.local/bin` (or `/usr/local/bin` when run as root).
Set `KLANG_INSTALL_DIR` to choose another directory.

Build from source instead:

```sh
cargo install --path .
```

### Build requirements

- Rust stable
- ALSA headers (`alsa-lib` on Arch, `libasound2-dev` on Debian/Ubuntu)
- PipeWire with `pipewire-pulse` tools: `pactl` + `parec` (preferred), and
  `pw-record` / `pw-cat` fallbacks

Desktop monitor capture resolves the active default sink with
`pactl get-default-sink` and records `<sink>.monitor`. If no monitor source
exists, Desktop is marked unavailable instead of silently recording the mic.
Microphone capture uses the default non-monitor source. Both are captured
simultaneously by default.

## Usage

```sh
klang                              # launch the TUI
klang index ~/Music                # parallel, resumable, first 120s per track
klang index ~/Music --full         # fingerprint complete tracks
klang identify track.flac          # one-shot identification
klang identify track.flac --warp all-warps
klang debug-audio                  # 3s Desktop+Mic capture/Shazam diagnostics
```

`debug-audio` prints the resolved PipeWire device names, true dBFS levels,
per-band constellation peak counts, and the raw Shazam HTTP status + response.

## Keybindings

| Key | Action |
| --- | --- |
| `j` / `k` or `↑` / `↓` | Scroll History / Lyrics |
| `l` / `;` or `←` / `→` | Switch focus pane (Details / Lyrics / History) |
| `Space` | Pause / resume live listening |
| `Enter` | Scan the current audio immediately |
| `s` | Cycle input: Desktop + Mic → Desktop Only → Mic Only |
| `w` | Cycle warp probing: Normal → Sped-up → Slowed → All warps |
| `y` | Copy `Artist - Title` to the clipboard |
| `x` | Run the configured `on_match_cmd` hook |
| `i` | Index a local music directory inline |
| `q` / `Esc` | Quit |

## Configuration

`~/.config/klang/config.toml` is created on first run:

```toml
auto_listen = true
sample_window_secs = 8
acoustid_api_key = ""

# Optional shell hook run with `x`.
# Receives KLANG_TITLE, KLANG_ARTIST, KLANG_ALBUM, KLANG_SOURCE,
# KLANG_INPUT, and KLANG_CONFIDENCE.
on_match_cmd = ""
```

The local fingerprint index and match history live in
`~/.local/share/klang/klang.db`.

## Notes

- Local matching uses a custom combinatorial fingerprint and supports
  `+8%` / `+15%` sped-up and slowed-down probes.
- Cloud recognition is optional and fails gracefully when offline; the TUI
  remains fully usable with a local library.
- Synced lyrics are fetched from [LRCLIB](https://lrclib.net).

## License

MIT
