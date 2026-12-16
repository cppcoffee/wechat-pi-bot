# wechat-pi-bot

English · [简体中文](README.zh.md)

A small Rust bridge that turns WeChat (iLink) private chats into a front end for the local Pi coding agent. Only text messages from the account owner are handled; replies go back to the same chat, and other chats and groups are ignored. No OpenClaw or public webhook is needed.

## Requirements

- macOS or Linux
- Rust 1.89+
- Pi 1.10 CLI, already signed in to a model

## Setup

```sh
pi --print --no-session 'Reply OK'
cargo run --release -- login   # scan the QR code with WeChat
cargo run --release -- run     # start listening
```

Run `login` and `run` from the same directory, and keep the machine awake while the bot runs. If the WeChat session expires, stop `run` and scan again.

## Configuration

`run` reads an optional [`config.toml`](config.toml) from the startup directory. Changes apply after a restart; missing keys use the defaults below.

| Key | Default | Meaning |
| --- | --- | --- |
| `pi.timeout_secs` | `7200` | Maximum wait for one Pi reply |
| `pi.working_directory` | `.` | Initial Pi working directory, relative to the startup directory; a `/cd` selection takes precedence |
| `log.directory` | Platform log directory | Log folder, relative to the startup directory |
| `log.retain_days` | `7` | Days to keep rotated logs |
| `log.max_size_mib` | `20` | Rotate a log file once it reaches this size |

The bundled config writes logs to `logs/`. Pi keeps using the model configured on this machine.

## Chat commands

Send these in the bound private chat:

- `/help` or `/h` – show available commands
- `/ls` – list files and folders in the current directory
- `/cd <directory>` – change the Pi working directory (starts a new conversation); names with spaces work, e.g. `/cd My Project`
- `/clear` – delete the stored Pi history for this conversation and start over
- `/new` – start a new conversation
- `/restart` – restart the bot in place with `execve`: same PID, and the state lock is released and re-taken
- `/esc` – abort the reply Pi is working on, like pressing Esc in Pi (Pi answers `Operation aborted`); other messages sent meanwhile get a busy notice
- `/quit`, `/q` or `/exit` – end the conversation; the next message starts a new one

`/clear` only removes local Pi session files. It cannot delete messages inside the WeChat app, because the iLink API offers no such call.

The selected working directory is saved in `.wechat-pi-bot/state.toml` and survives restarts.

## Files

- `.wechat-pi-bot/state.toml` – WeChat credentials, polling cursor, current session ID and working directory. Never commit or share it.
- `.wechat-pi-bot/pi-agent-sessions/` – Pi conversation records.
- `logs/` – runtime logs, ignored by Git. They contain no chat text or credentials.

## Notes

- Pi runs with the current user's permissions and its configured tools. **This is not a sandbox** and there is no per-command approval, so only bind an account you trust.
- Messages and any files Pi reads may be sent to the configured model provider.
- Messages are handled one at a time, but `/esc` is read while Pi is still working. Pi runs in RPC mode, so a running turn can be aborted without killing the conversation. Replies are kept short for the chat window, and anything over 4000 bytes is truncated.
- The bot claims a message batch before running Pi, so a crash or a failed send does not replay side effects; unfinished messages are not retried automatically.

WeChat iLink reference: [Tencent/openclaw-weixin](https://github.com/Tencent/openclaw-weixin) 2.4.10.
