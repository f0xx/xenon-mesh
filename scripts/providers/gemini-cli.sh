#!/bin/sh
# Gemini CLI (`gemini`). Listed only when that binary is installed.
# Headless and plan mode: it can read, and it does not auto-approve edits.
# python3 - reads this program from stdin, so the request JSON stays on fd 3.
exec 3<&0
exec python3 - "$@" 3<&3 <<'PY'
import json, os, shutil, subprocess, sys

def find_bin(name):
    found = shutil.which(name)
    if found:
        return found
    for directory in ("/usr/local/bin", "/usr/bin", "/bin"):
        path = os.path.join(directory, name)
        if os.path.isfile(path) and os.access(path, os.X_OK):
            return path
    return ""

def transcript(req):
    lines = []
    sys_msg = (req.get("system") or "").strip()
    if sys_msg:
        lines.append(f"system:\n{sys_msg}")
    for msg in req.get("messages") or []:
        role = msg.get("role") or "user"
        text = (msg.get("content") or "").strip()
        if text:
            lines.append(f"{role}:\n{text}")
    return "\n\n".join(lines).strip()

def read_request():
    raw = os.fdopen(3).read()
    return json.loads(raw) if raw.strip() else {}

def main():
    req = read_request()
    prompt = transcript(req)
    if not prompt:
        print("gemini cli needs a prompt", file=sys.stderr)
        sys.exit(1)
    binary = find_bin("gemini")
    if not binary:
        print("gemini is not installed", file=sys.stderr)
        sys.exit(2)
    model = (req.get("model") or os.environ.get("XMESH_MODEL") or "").strip()
    cmd = [
        binary, "--skip-trust", "--approval-mode", "plan",
        "-p", "Reply in text. Do not open an interactive session.",
    ]
    if model and model not in ("gemini", "default"):
        cmd.extend(["-m", model])
    try:
        out = subprocess.run(cmd, input=prompt, capture_output=True, text=True, timeout=540)
    except subprocess.TimeoutExpired:
        print("gemini cli timed out", file=sys.stderr)
        sys.exit(1)
    if out.returncode != 0:
        err = (out.stderr or out.stdout or "gemini cli failed").strip().replace("\n", " ")
        print(err[:400], file=sys.stderr)
        sys.exit(out.returncode or 1)
    text = (out.stdout or "").strip()
    if not text:
        print("gemini cli returned an empty reply", file=sys.stderr)
        sys.exit(1)
    sys.stdout.write(text)

if __name__ == "__main__":
    if len(sys.argv) > 1 and sys.argv[1] == "--self-test":
        assert find_bin("xmesh-missing-cli") == ""
        assert "user:\nhi" in transcript({"system": "be brief", "messages": [{"role": "user", "content": "hi"}]})
        if not os.isatty(3):
            piped = read_request()
            if piped:
                assert "ping" in transcript(piped)
        sys.exit(0)
    main()
PY
