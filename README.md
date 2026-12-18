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

## Run as a background service

### macOS (launchd)

Install the LaunchAgent as your macOS user. It starts the bot at login and relaunches it when it exits. Run `cargo build --locked --release` from the project directory, then copy the template.

```sh
mkdir -p "$HOME/Library/LaunchAgents" "$HOME/Library/Logs"
plist="$HOME/Library/LaunchAgents/com.wechat-pi-bot.plist"
cp deploy/launchd/com.wechat-pi-bot.plist "$plist"
open -e "$plist"
```

Replace `/Users/YOUR_USER` with your actual home path and set the full path to the binary. LaunchAgents do not load your shell configuration. If Pi or Node is installed elsewhere, add the parent directories shown by `command -v pi` and `command -v node` to the template's `PATH`.

The template starts the bot in your home directory. You can reuse a WeChat binding created there. For the first login, stop any foreground instance and run the binary with `login` from the configured `WorkingDirectory`.

```sh
plutil -lint "$plist"
launchctl bootstrap "gui/$(id -u)" "$plist"
launchctl print "gui/$(id -u)/com.wechat-pi-bot"
```

To stop the agent, run `launchctl bootout "gui/$(id -u)" "$plist"`. Startup errors go to `~/Library/Logs/wechat-pi-bot-launchd.log`. Runtime logs default to `~/Library/Logs/wechat-pi-bot/` and can be relocated via `log.directory` in the startup directory's `config.toml`.

### Linux (systemd)

The unit starts the bot in `/root`. Before installing, check `WorkingDirectory`, `ExecStart`, `HOME`, and `PATH` against your installation. Run Pi setup and WeChat login as the service user. If you use a non-root account, set `User=` under `[Service]` as well. Stop any foreground instance, then run these commands from the project directory. [Service file](deploy/systemd/wechat-pi-bot.service)

```sh
cargo build --locked --release
sudo install -m 0644 deploy/systemd/wechat-pi-bot.service /etc/systemd/system/wechat-pi-bot.service
sudo systemctl daemon-reload
sudo systemctl enable --now wechat-pi-bot
sudo systemctl status wechat-pi-bot
```

Use `sudo systemctl restart wechat-pi-bot` after updating an active service. Startup errors are available via `sudo journalctl -u wechat-pi-bot -f`.

## Configuration

`run` reads an optional [`config.toml`](config.toml) from the startup directory. Changes apply after a restart; missing keys use the defaults below.

| Key | Default | Meaning |
| --- | --- | --- |
| `pi.idle_timeout_secs` | `7200` | Close the Pi process after this many consecutive idle seconds; does not limit task duration (`timeout_secs` is a legacy alias) |
| `pi.working_directory` | `.` | Initial Pi working directory, relative to the startup directory; a `/cd` selection takes precedence |
| `log.directory` | Platform log directory | Log folder, relative to the startup directory |
| `log.retain_days` | `7` | Days to keep rotated logs |
| `log.max_size_mib` | `20` | Rotate a log file once it reaches this size |

The bundled config writes logs to `logs/`. Pi keeps using the model configured on this machine.

## Chat commands

Send these in the bound private chat:

- `/help`, `/h` – show commands
- `/ls [dir]` – list files, or another directory relative to the current one
- `/cd <dir>` – switch directories, close the old Pi process, and start a new conversation on the next request
- `/clear` – delete stored history
- `/new`, `/n` – select a new conversation and close the current Pi process
- `/restart`, `/r` – restart the bot
- `/esc`, `/e` – stop the current task and return queued input
- `/later <text>` – run a follow-up after the current task finishes
- `/session` – show Pi session status
- `/status` – show the run state, queue, and pending counts
- `/drop [number|prefix]` – list queued input or drop one by its number or matching prefix
- `/model [provider/model]` – list or select a model
- `/thinking [level]` – show or set the thinking level
- `/commands` – list Pi skills, templates, and extension commands
- `/skill` – list skills
- `/skill <name> [args]` – use a skill
- `/quit`, `/q`, `/exit` – close Pi and end the current conversation; keep the WeChat bot running

`/clear` only removes local Pi session files. It cannot delete messages inside the WeChat app, because the iLink API offers no such call.

The selected working directory is saved in `.wechat-pi-bot/state.toml` and survives restarts.

## Files

- `.wechat-pi-bot/state.toml` – WeChat credentials, polling cursor, pending messages and replies, current session ID and working directory. Never commit or share it.
- `.wechat-pi-bot/pi-agent-sessions/` – Pi conversation records.
- `logs/` – runtime logs, ignored by Git. They contain no chat text or credentials.

## Notes

- Pi runs with the current user's permissions and its configured tools. **This is not a sandbox** and there is no per-command approval, so only bind an account you trust.
- Messages and any files Pi reads may be sent to the configured model provider.
- One Pi RPC process serves the conversation. It closes after two hours of continuous idle time by default, without waiting for outstanding WeChat sends; the next request resumes the saved session. Running and queued tasks are not subject to this idle timeout. While Pi works, ordinary text steers the current task, like Enter in the terminal; `/later` waits until the task ends. `/esc` returns pending text instead of automatically running it. Replies are split at UTF-8 boundaries into messages of at most 4000 bytes.
- Incoming messages and the polling cursor are saved together. Replies are queued on disk and sent in order, independently of Pi. A restart resumes work that was never handed to Pi and retries saved replies with the same `client_id`; it reports interrupted work instead of rerunning tools. Actual deduplication depends on WeChat. A large backlog pauses new work or polling until the queue drains.
- Extensions that ask for interactive input are cancelled with a notice. Terminal-only controls are not available in WeChat.

WeChat iLink reference: [Tencent/openclaw-weixin](https://github.com/Tencent/openclaw-weixin) 2.4.10.
