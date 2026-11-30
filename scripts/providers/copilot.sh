#!/bin/sh
# GitHub Copilot cloud agent. The token stays in the environment
# (XMESH_API_KEY, GITHUB_TOKEN, or `gh` auth). Nothing from that file is printed.
# Repo map: XMESH_GITHUB_REPOS=channel=owner/repo,channel2=owner/repo2
# One default: XMESH_GITHUB_OWNER and XMESH_GITHUB_REPO.
# python3 - reads this program from stdin, so the request JSON stays on fd 3.
exec 3<&0
exec python3 - "$@" 3<&3 <<'PY'
import json, os, shutil, subprocess, sys, urllib.request

API = "2026-03-10"

def token():
    for name in ("XMESH_API_KEY", "GITHUB_TOKEN", "GH_TOKEN"):
        value = os.environ.get(name, "").strip()
        if value and not value.startswith("PASTE_"):
            return value
    return ""

def gh_ready():
    if not shutil.which("gh"):
        return False
    try:
        out = subprocess.run(["gh", "auth", "status"], capture_output=True, text=True, timeout=8)
    except Exception:
        return False
    return out.returncode == 0

def channel_of(req):
    system = req.get("system") or ""
    mark = "channel `"
    start = system.find(mark)
    if start < 0:
        return ""
    start += len(mark)
    end = system.find("`", start)
    if end < 0:
        return ""
    return system[start:end].strip()

def repo_for(channel):
    leaf = channel.split("/")[-1] if channel else ""
    if leaf.startswith("local/"):
        leaf = leaf[6:]
    mapping = os.environ.get("XMESH_GITHUB_REPOS", "")
    for part in mapping.split(","):
        part = part.strip()
        if not part or "=" not in part:
            continue
        name, repo = part.split("=", 1)
        if name.strip() == channel or name.strip() == leaf:
            return repo.strip()
    owner = os.environ.get("XMESH_GITHUB_OWNER", "").strip()
    repo = os.environ.get("XMESH_GITHUB_REPO", "").strip()
    if owner and repo:
        return owner + "/" + repo
    if owner and leaf:
        return owner + "/" + leaf
    return ""

def call(method, path, body, key):
    data = None if body is None else json.dumps(body).encode()
    if key:
        req = urllib.request.Request(
            "https://api.github.com" + path,
            data=data,
            method=method,
            headers={
                "Accept": "application/vnd.github+json",
                "Authorization": "Bearer " + key,
                "X-GitHub-Api-Version": API,
                "Content-Type": "application/json",
                "User-Agent": "xmeshd",
            },
        )
        try:
            with urllib.request.urlopen(req, timeout=45) as resp:
                return resp.status, resp.read().decode()
        except urllib.error.HTTPError as exc:
            return exc.code, exc.read().decode(errors="replace")
    if not gh_ready():
        return 0, ""
    cmd = ["gh", "api", "--method", method, "-H", "Accept: application/vnd.github+json",
           "-H", "X-GitHub-Api-Version: " + API, path]
    if body is not None:
        cmd.extend(["--input", "-"])
    try:
        out = subprocess.run(cmd, input=json.dumps(body or {}), capture_output=True, text=True, timeout=45)
    except Exception as exc:
        return 0, str(exc)
    return (201 if out.returncode == 0 else out.returncode), (out.stdout or out.stderr)

def read_request():
    raw = os.fdopen(3).read()
    return json.loads(raw) if raw.strip() else {}

def main():
    req = read_request()
    messages = req.get("messages") or []
    prompt = ""
    for msg in reversed(messages):
        text = (msg.get("content") or "").strip()
        if text:
            prompt = text
            break
    if not prompt:
        print("copilot needs a prompt", file=sys.stderr)
        sys.exit(1)
    repo = repo_for(channel_of(req))
    if repo.count("/") != 1:
        print("set XMESH_GITHUB_REPOS=channel=owner/repo for this channel", file=sys.stderr)
        sys.exit(1)
    owner, name = repo.split("/", 1)
    key = token()
    if not key and not gh_ready():
        print("copilot needs GITHUB_TOKEN or a logged-in gh cli", file=sys.stderr)
        sys.exit(1)
    via = "token" if key else "gh"
    body = {
        "prompt": prompt[:12000],
        "base_ref": os.environ.get("XMESH_GITHUB_BASE", "main").strip() or "main",
        "create_pull_request": "pull request" in prompt.lower(),
    }
    status, payload = call("POST", f"/agents/repos/{owner}/{name}/tasks", body, key)
    try:
        parsed = json.loads(payload) if payload.strip().startswith("{") else {}
    except Exception:
        parsed = {}
    if status not in (200, 201) or not parsed.get("id"):
        brief = (payload or "no response").replace("\n", " ")[:240]
        print(f"copilot task was not started ({status}) via {via}: {brief}", file=sys.stderr)
        sys.exit(1)
    task = parsed.get("id")
    state = parsed.get("state") or "queued"
    url = parsed.get("html_url") or parsed.get("url") or ""
    sys.stdout.write(
        f"Copilot cloud agent task `{task}` is {state} on `{owner}/{name}` via {via}.\n"
        f"{url}\n"
        "The task runs on GitHub. It does not change the local branch.\n"
    )

if __name__ == "__main__":
    if len(sys.argv) > 1 and sys.argv[1] == "--self-test":
        os.environ["XMESH_GITHUB_REPOS"] = "xenon-mesh=f0xx/xenon-mesh"
        assert repo_for("xenon-mesh") == "f0xx/xenon-mesh"
        assert repo_for("local/xenon-mesh") == "f0xx/xenon-mesh"
        assert channel_of({"system": "You are in channel `local/xenon-mesh`."}) == "local/xenon-mesh"
        assert gh_ready() in (True, False)
        sys.exit(0)
    main()
PY
