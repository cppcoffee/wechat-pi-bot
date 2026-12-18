#!/usr/bin/env python3
"""Exercise the bridge with synthetic traffic and a fake Pi. No live credentials.

Usage: python3 tests/rpc_bridge.py /path/to/loopback-only/wechat-pi-bot
Build that binary in a temporary copy: in src/ilink/client.rs set https_only(false)
and replace endpoint's host checks with an assertion that host_str() is 127.0.0.1.
"""
import base64
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import threading
import time
import tomllib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PI = r'''
import json, os, sys
from pathlib import Path

home = Path(__file__).parent
pending = {"steer": [], "followUp": []}
active = False
session = sys.argv[sys.argv.index("--session-id") + 1]

def emit(**row):
    print(json.dumps(row), flush=True)

for line in sys.stdin:
    cmd = json.loads(line)
    kind = cmd["type"]
    if kind == "extension_ui_response":
        assert cmd["cancelled"] is True
        respond(dialog, disposition="handled")
        continue
    def respond(command, **data):
        emit(type="response", command=command["type"], id=command["id"], success=True, data=data)
    with (home / "rpc.jsonl").open("a") as f:
        f.write(json.dumps({"pid": os.getpid(), "cwd": os.getcwd(), "session": session, **cmd}) + "\n")
    if kind == "prompt":
        text = cmd["message"]
        if text == "/dialog":
            dialog = cmd
            emit(type="extension_ui_request", id="dialog", method="confirm", title="Synthetic dialog")
        elif active:
            pending[cmd["streamingBehavior"]].append(text)
            respond(cmd, disposition="queued")
        else:
            respond(cmd, disposition="started")
            active = text == "hold"
            if not active:
                emit(type="message_end", message={"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"answer: " + text}]})
                emit(type="agent_settled", aborted=False)
    elif kind == "clear_queue":
        respond(cmd, steering=pending["steer"], followUp=pending["followUp"])
        pending = {"steer": [], "followUp": []}
    elif kind == "abort":
        assert not any(pending.values())
        active = False
        emit(type="agent_settled", aborted=True)
        respond(cmd)
    elif kind == "new_session":
        session = "87654321-4321-4321-8321-cba987654321"
        respond(cmd, cancelled=False)
    elif kind == "get_state":
        respond(cmd, sessionId=session)

(home / f"exited-{os.getpid()}").touch()
'''


def until(check):
    deadline = time.monotonic() + 12
    while time.monotonic() < deadline:
        if check():
            return
        time.sleep(.025)
    raise AssertionError("timed out waiting for expected state")


def main(binary):
    inputs, attempts, accepted = [], [], []
    allow_send = threading.Event()
    fake_owner = "synthetic-owner"

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_POST(self):
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            code, result = 200, {"ret": 0}
            if self.path.endswith("/getupdates"):
                start = int(body["get_updates_buf"])
                batch = inputs[start:]
                if not batch:
                    time.sleep(.10)
                result.update(get_updates_buf=str(start + len(batch)), msgs=[
                    {"from_user_id": fake_owner, "message_type": 1,
                     "context_token": str(index), "item_list": [
                        {"type": 1, "text_item": {"text": text}}]}
                    for index, text in enumerate(batch, start)
                ])
            elif self.path.endswith("/sendmessage"):
                message = body["msg"]
                row = (message["client_id"], message["item_list"][0]["text_item"]["text"])
                attempts.append(row)
                if allow_send.is_set():
                    accepted.append(row)
                else:
                    code = 503
            payload = json.dumps(result).encode()
            self.send_response(code)
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            try:
                self.wfile.write(payload)
            except (BrokenPipeError, ConnectionResetError):
                pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    proc = None
    try:
        with tempfile.TemporaryDirectory() as directory:
            work = Path(directory)
            state_dir = work / ".wechat-pi-bot"
            state_dir.mkdir(mode=0o700)
            state_file = state_dir / "state.toml"
            state_file.write_bytes(base64.b64encode(f'''base = "http://127.0.0.1:{server.server_port}"
owner = "{fake_owner}"
token = "synthetic-token"
cursor = "0"
pi_session = "12345678-1234-4234-8234-123456789abc"
'''.encode()))
            state_file.chmod(0o600)
            fake_pi = work / "pi"
            fake_pi.write_text(f"#!{sys.executable}\n" + PI)
            fake_pi.chmod(0o700)
            config = work / "config.toml"
            def set_idle_timeout(seconds):
                config.write_text(f'[log]\ndirectory = "logs"\n[pi]\nidle_timeout_secs = {seconds}\n')

            set_idle_timeout(60)
            records = work / "rpc.jsonl"

            def rpc():
                if not records.exists():
                    return []
                return [json.loads(line) for line in records.read_text().splitlines() if line.endswith("}")]

            def snapshot():
                return tomllib.loads(base64.b64decode(state_file.read_bytes()).decode())

            def start():
                return subprocess.Popen([binary, "run"], cwd=work, start_new_session=True,
                                        env={"HOME": directory, "PATH": directory})

            def stop(process):
                if process.poll() is None:
                    os.killpg(process.pid, signal.SIGKILL)
                process.wait(timeout=5)

            proc = start()
            try:
                inputs.extend(["/help", "hold"])
                until(lambda: attempts and any(r.get("message") == "hold" for r in rpc()))
                inputs.extend(["steering", "/later trailing"])
                until(lambda: any(r.get("message") == "steering" for r in rpc())
                      and any(r.get("message") == "trailing" for r in rpc()))
                assert not accepted  # HTTP 503 has not blocked Pi or polling.
                messages = {r["message"]: r["streamingBehavior"] for r in rpc() if r["type"] == "prompt"}
                assert messages == {"hold": "steer", "steering": "steer", "trailing": "followUp"}
                inputs.extend(["/esc", "/dialog", "  fresh input  "])
                until(lambda: any(r.get("message") == "  fresh input  " for r in rpc()))
                records_before_restart = rpc()
                order = [r["type"] for r in records_before_restart]
                assert order.index("clear_queue") < order.index("abort")
                assert len({r["pid"] for r in records_before_restart}) == 1
                until(lambda: not snapshot().get("inbox"))
                saved = snapshot()["outbox"]
                assert any("steering\ntrailing" in row["text"] for row in saved)
                assert any("dialog was cancelled" in row["text"] for row in saved)
                assert any("answer:   fresh input" in row["text"] for row in saved)
                inputs.append("hold")
                until(lambda: any(row["phase"]["status"] == "running" for row in snapshot().get("inbox", [])))
                until(lambda: sum(r.get("message") == "hold" for r in rpc()) == 2)
                stop(proc)
                allow_send.set()
                proc = start()
                until(lambda: len(accepted) == len(saved) + 1)
                assert accepted[:len(saved)] == [(row["id"], row["text"]) for row in saved]
                assert attempts[0] == accepted[0]
                assert "will not be run again" in accepted[-1][1]
                assert sum(r.get("message") == "hold" for r in rpc()) == 2
                print("PASS: steering, follow-up, Esc, dialog cancellation, RPC reuse, send isolation, durable retry, no replay")
                stop(proc)
                set_idle_timeout(1)
                allow_send.clear()
                proc = start()

                def asked(text):
                    return next((r for r in rpc() if r.get("message") == text), None)

                def exited(record):
                    return (work / f'exited-{record["pid"]}').exists()

                inputs.append("idle-before")
                until(lambda: asked("idle-before"))
                first = asked("idle-before")
                until(lambda: exited(first))
                assert snapshot()["outbox"], "pending sends must not prevent Pi reclamation"
                inputs.extend(["idle-after", "hold"])
                until(lambda: sum(r.get("message") == "hold" for r in rpc()) == 3)
                second = asked("idle-after")
                assert first["pid"] != second["pid"] and first["session"] == second["session"]
                assert rpc()[-1]["pid"] == second["pid"]

                # A lifecycle command is handled immediately and stops the active Pi run.
                inputs.append("/new")
                until(lambda: exited(second))
                inputs.append("after-new")
                until(lambda: asked("after-new"))
                fresh = asked("after-new")
                assert fresh["pid"] != second["pid"]
                assert fresh["session"] != second["session"]

                target = (work / "subdir").resolve()  # Pi reports physical cwds
                target.mkdir()
                configured = work.resolve()

                def replied(text):
                    return any(text in row["text"] for row in snapshot().get("outbox", []))

                inputs.extend(["/cd .", "/cd missing"])
                until(lambda: replied("Already in") and replied("Could not change directory"))
                inputs.append("same-directory")
                until(lambda: asked("same-directory"))
                assert asked("same-directory")["pid"] == fresh["pid"]

                inputs.append("/cd subdir")
                until(lambda: exited(fresh))
                inputs.append("after-cd")
                until(lambda: asked("after-cd"))
                cd_record = asked("after-cd")

                inputs.append("/new")
                until(lambda: exited(cd_record))
                inputs.append("after-new-reset")
                until(lambda: asked("after-new-reset"))
                new_record = asked("after-new-reset")

                inputs.append("/quit")
                until(lambda: exited(new_record))
                inputs.append("after-quit")
                until(lambda: asked("after-quit"))
                quit_record = asked("after-quit")

                inputs.append("/exit")
                until(lambda: exited(quit_record))
                inputs.append("after-exit")
                until(lambda: asked("after-exit"))
                exit_record = asked("after-exit")

                chain = [fresh, cd_record, new_record, quit_record, exit_record]
                assert len({r["pid"] for r in chain}) == 5
                assert all(a["session"] != b["session"] for a, b in zip(chain, chain[1:]))
                assert all(exited(r) for r in chain[:-1])
                assert [r["cwd"] for r in chain] == [str(configured), str(target), str(configured), str(configured), str(configured)]
                assert "working_directory" not in snapshot()
                assert proc.poll() is None
                print("PASS: idle reclaim with pending WeChat sends, busy survival, /new, /cd, /quit, /exit")
            finally:
                stop(proc)
    finally:
        server.shutdown()
        server.server_close()


if __name__ == "__main__":
    main(str(Path(sys.argv[1]).resolve()))
