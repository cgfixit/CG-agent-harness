#!/usr/bin/env bash
# Own one disposable home and one loopback `serve` for a verification run.
# Evidence is the directory you pass. Cleanup deletes the home and the process
# it started. It does not delete that directory.
set -euo pipefail

usage() {
  printf '%s\n' \
    "usage: drive.sh launch EVIDENCE" \
    "       drive.sh doctor EVIDENCE" \
    "       drive.sh account EVIDENCE" \
    "       drive.sh cleanup EVIDENCE" \
    "EVIDENCE must be a new directory outside the checkout." \
    "Set CGAH_BIN to the cgagentharness binary." \
    "If CGAH_BIN is unset, CARGO_TARGET_DIR must already hold release or debug and must sit outside the checkout." >&2
  exit 2
}

repo_of_script() {
  if [[ -n "${CGAH_REPO:-}" ]]; then
    (cd "$CGAH_REPO" && pwd -P)
    return
  fi
  (cd "$(dirname "${BASH_SOURCE[0]}")/../../../.." && pwd -P)
}

refuse() {
  printf 'drive.sh: %s\n' "$1" >&2
  exit 4
}

fail() {
  printf 'drive.sh: %s\n' "$1" >&2
  exit 2
}

owned_tmpdir() {
  local path=$1 prefix=$2
  local base dir tmp root
  [[ -n "$path" && "$path" != "/" ]] || return 1
  base=$(basename -- "$path")
  [[ "$base" == "$prefix".* ]] || return 1
  dir=$(cd "$(dirname -- "$path")" && pwd -P) || return 1
  # macOS TMPDIR is under /var/folders and /tmp is a symlink of /private/tmp.
  # Compare the resolved parent with the resolved temp root.
  root=${TMPDIR:-/tmp}
  root=${root%/}
  tmp=$(cd "$root" && pwd -P) || return 1
  [[ "$dir" == "$tmp" ]] || return 1
  [[ "$dir/$base" == "$path" ]] || return 1
}

abs_path() {
  python3 -c 'import os, sys; print(os.path.realpath(sys.argv[1]))' "$1"
}

file_sha256() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk 'NR == 1 { print $1 }'
  else
    shasum -a 256 "$1" | awk 'NR == 1 { print $1 }'
  fi
}

same_server() {
  python3 - "$1" "$2" "$3" <<'PY'
import os, subprocess, sys
pid, home, bin_path = sys.argv[1:]
needle = f"CGAGENTHARNESS_HOME={home}"
want = os.path.realpath(bin_path) if os.path.exists(bin_path) else os.path.abspath(bin_path)
if os.path.isdir(f"/proc/{pid}"):
    raw = open(f"/proc/{pid}/environ", "rb").read().split(b"\0")
    if needle.encode() not in raw:
        sys.exit(1)
    exe = os.readlink(f"/proc/{pid}/exe")
    deleted = exe.endswith(" (deleted)")
    if deleted:
        exe = exe[: -len(" (deleted)")]
    got = os.path.abspath(exe) if deleted else os.path.realpath(exe)
    sys.exit(0 if got == want else 1)
env = subprocess.check_output(["ps", "-p", pid, "-wwE"], text=True, errors="replace")
if needle not in env:
    sys.exit(1)
text = subprocess.check_output(
    ["lsof", "-nP", "-a", "-p", pid, "-d", "txt", "-Fn"], text=True, errors="replace"
)
paths = [line[1:] for line in text.splitlines() if line.startswith("n") and len(line) > 1]
sys.exit(0 if any(os.path.exists(path) and os.path.realpath(path) == want for path in paths) else 1)
PY
}

stop_owned() {
  local pid=$1 home=$2 bin=$3
  [[ "$pid" =~ ^[0-9]+$ ]] || return 0
  [[ -n "$bin" ]] || return 1
  if kill -0 "$pid" 2>/dev/null; then
    same_server "$pid" "$home" "$bin" || return 1
    # BSD kill rejects a "--" end-of-options marker. A leading dash is the group.
    kill -TERM "-$pid" 2>/dev/null || kill -TERM "$pid" 2>/dev/null || true
    local _i
    for _i in 1 2 3 4 5 6 7 8 9 10; do
      kill -0 "$pid" 2>/dev/null || break
      sleep 0.2
    done
    if kill -0 "$pid" 2>/dev/null; then
      kill -KILL "-$pid" 2>/dev/null || kill -KILL "$pid" 2>/dev/null || true
    fi
  fi
}

remove_owned() {
  local path=$1 prefix=$2
  owned_tmpdir "$path" "$prefix" || refuse "refusing to delete $path"
  rm -rf -- "$path"
}

write_env() {
  local dest=$1
  umask 077
  cat >"$dest" <<EOF
CGAGENTHARNESS_HOME=$(printf '%q' "$home")
CGAH_USER_HOME=$(printf '%q' "$user_home")
CGAH_PID=$(printf '%q' "$pid")
CGAH_PORT=$(printf '%q' "$port")
CGAH_URL=$(printf '%q' "$url")
CGAH_BIN=$(printf '%q' "$bin")
CGAH_REPO=$(printf '%q' "$repo")
CGAH_EVIDENCE=$(printf '%q' "$evidence")
CGAH_SOURCE_SHA=$(printf '%q' "$source_sha")
CGAH_BIN_SHA256=$(printf '%q' "$bin_sha")
EOF
}

load_env() {
  local evidence=$1 file
  file=$evidence/run.env
  [[ -f "$file" ]] || fail "no run.env in $evidence"
  # The file is written only by write_env, with %q quoting.
  # shellcheck disable=SC1090
  source "$file"
  [[ -n "${CGAGENTHARNESS_HOME:-}" && -n "${CGAH_PID:-}" && -n "${CGAH_PORT:-}" && -n "${CGAH_URL:-}" && -n "${CGAH_BIN:-}" ]] || fail "run.env is incomplete"
}

listener_owned() {
  python3 - "$1" "$2" <<'PY'
import os, pathlib, subprocess, sys
pid, port = sys.argv[1], int(sys.argv[2])
if not os.path.isdir(f"/proc/{pid}/fd"):
    try:
        text = subprocess.check_output(
            ["lsof", "-nP", "-a", "-p", pid, f"-iTCP@127.0.0.1:{port}", "-sTCP:LISTEN"],
            text=True,
            errors="replace",
        )
    except (OSError, subprocess.CalledProcessError):
        sys.exit(1)
    sys.exit(0 if "LISTEN" in text else 1)
hexport = f"{port:04X}"
inodes = set()
for fd in pathlib.Path(f"/proc/{pid}/fd").iterdir():
    try:
        target = os.readlink(fd)
    except OSError:
        continue
    if target.startswith("socket:[") and target.endswith("]"):
        inodes.add(target[8:-1])
found = False
text = pathlib.Path(f"/proc/{pid}/net/tcp").read_text()
for line in text.splitlines()[1:]:
    parts = line.split()
    local, state, inode = parts[1], parts[3], parts[9]
    host, hex_port = local.split(":")
    # /proc/net/tcp writes 127.0.0.1 as 0100007F. serve binds that address.
    if state == "0A" and hex_port.upper() == hexport and inode in inodes and host == "0100007F":
        found = True
        break
sys.exit(0 if found else 1)
PY
}

status_ok() {
  local mode=$1 version=$2
  python3 -c '
import json, sys
mode, version = sys.argv[1], sys.argv[2]
data = json.load(sys.stdin)
if data.get("version") != version:
    sys.exit(1)
if mode == "closed":
    sys.exit(0 if data.get("auth_enabled") is True and data.get("status") == "login required for operational details" else 1)
if mode == "open":
    sys.exit(0 if isinstance(data.get("home"), str) and data["home"] and "status" not in data else 1)
sys.exit(1)
' "$mode" "$version"
}

version_of() {
  "$1" --version | awk 'NR == 1 { print $NF }'
}

launch() {
  local evidence=$1
  [[ -n "$evidence" ]] || usage
  [[ "$evidence" != -* ]] || usage
  repo=$(repo_of_script)
  [[ -d "$repo/.git" || -f "$repo/.git" ]] || fail "cannot find the checkout from $repo"
  bin=${CGAH_BIN:-}
  local inferred=0
  if [[ -z "$bin" && -n "${CARGO_TARGET_DIR:-}" ]]; then
    inferred=1
    if [[ -x "$CARGO_TARGET_DIR/release/cgagentharness" ]]; then
      bin=$CARGO_TARGET_DIR/release/cgagentharness
    elif [[ -x "$CARGO_TARGET_DIR/debug/cgagentharness" ]]; then
      bin=$CARGO_TARGET_DIR/debug/cgagentharness
    fi
  fi
  [[ -n "$bin" && -x "$bin" ]] || fail "set CGAH_BIN to an executable cgagentharness"
  bin=$(abs_path "$bin")
  if [[ "$inferred" -eq 1 && "$bin" == "$repo"/* ]]; then
    fail "CARGO_TARGET_DIR is inside the checkout; set CGAH_BIN to the binary you built"
  fi
  [[ ! -e "$evidence" ]] || refuse "evidence already exists: $evidence (pick a new directory)"
  local parent
  parent=$(dirname -- "$evidence")
  [[ -d "$parent" ]] || fail "evidence parent does not exist: $parent"
  parent=$(cd "$parent" && pwd -P)
  case "$parent/" in
    "$repo/"*) refuse "evidence must be outside the checkout" ;;
  esac
  evidence=$parent/$(basename -- "$evidence")
  mkdir -m 700 -- "$evidence"
  home=$(mktemp -d "${TMPDIR:-/tmp}/cgah-verify-home.XXXXXXXX")
  user_home=$(mktemp -d "${TMPDIR:-/tmp}/cgah-verify-user.XXXXXXXX")
  home=$(cd "$home" && pwd -P)
  user_home=$(cd "$user_home" && pwd -P)
  chmod 700 "$home" "$user_home"
  port=$(python3 - <<'PY'
import socket
s = socket.socket()
s.bind(("127.0.0.1", 0))
print(s.getsockname()[1])
s.close()
PY
)
  local attempt version
  [[ "$port" =~ ^[0-9]+$ && "$port" -ge 1024 && "$port" -le 65535 ]] || fail "could not choose a port"
  url="https://127.0.0.1:${port}"
  source_sha=$(git -C "$repo" rev-parse HEAD)
  bin_sha=$(file_sha256 "$bin")
  version=$(version_of "$bin")
  # Linux has setsid. macOS does not; python starts the new session, then execs.
  local -a starter
  if [[ "$(uname -s)" == "Linux" ]]; then
    starter=(setsid)
  else
    starter=(python3 -c 'import os,sys; os.setsid(); os.execvp(sys.argv[1], sys.argv[1:])')
  fi
  # env -i drops the operator's provider keys. Empty values still win over a home file.
  env -i \
    PATH="$PATH" \
    HOME="$user_home" \
    TMPDIR="${TMPDIR:-/tmp}" \
    CGAGENTHARNESS_HOME="$home" \
    CGAGENTHARNESS_AGENTIC_WRITE_DISABLE=1 \
    CGAGENTHARNESS_API_KEY= \
    CGAGENTHARNESS_WEBHOOK_TOKEN= \
    SERPAPI_API_KEY= \
    TAVILY_API_KEY= \
    FIRECRAWL_API_KEY= \
    GH_TOKEN= \
    GROK_API_KEY= \
    ANTHROPIC_API_KEY= \
    DEEPAGENT_API_KEY= \
    "${starter[@]}" "$bin" serve --host 127.0.0.1 --port "$port" >"$home/serve.log" 2>&1 &
  pid=$!
  for attempt in $(seq 1 120); do
    if ! kill -0 "$pid" 2>/dev/null; then
      cp -- "$home/serve.log" "$evidence/serve.log" 2>/dev/null || true
      printf '%s\n' "server exited before it was usable" >"$evidence/failure.txt"
      remove_owned "$home" cgah-verify-home
      remove_owned "$user_home" cgah-verify-user
      fail "server exited before it was usable; see $evidence/serve.log"
    fi
    if CGAGENTHARNESS_HOME="$home" "$bin" tls certificate >"$home/public-certificate.pem" 2>/dev/null \
      && curl --noproxy '*' --cacert "$home/public-certificate.pem" -fsS "$url/api/status" -o "$home/status.json" 2>/dev/null \
      && status_ok closed "$version" <"$home/status.json" \
      && [[ -s "$home/setup-code" ]] \
      && listener_owned "$pid" "$port"; then
      break
    fi
    if [[ "$attempt" -eq 120 ]]; then
      cp -- "$home/serve.log" "$evidence/serve.log" 2>/dev/null || true
      stop_owned "$pid" "$home" "$bin" || fail "could not confirm the server before stopping it"
      remove_owned "$home" cgah-verify-home
      remove_owned "$user_home" cgah-verify-user
      fail "server was not usable within 60s; see $evidence/serve.log"
    fi
    sleep 0.5
  done
  umask 077
  python3 - "$home/verify-password" <<'PY'
import secrets, string, sys
alphabet = string.ascii_letters + string.digits
sys.stdout = open(sys.argv[1], "w")
sys.stdout.write("".join(secrets.choice(alphabet) for _ in range(24)) + "\n")
PY
  chmod 600 "$home/verify-password"
  cp -- "$home/serve.log" "$evidence/serve.log"
  cp -- "$home/status.json" "$evidence/status-before.json"
  write_env "$evidence/run.env"
  chmod 600 "$evidence/run.env"
  cat >"$evidence/launch.txt" <<EOF
pid $pid
port $port
url $url
home $home
user_home $user_home
bin $bin
bin_sha256 $bin_sha
version $version
source_sha $source_sha
repo $repo
EOF
  chmod 600 "$evidence/launch.txt"
  printf 'ready %s pid %s evidence %s\n' "$url" "$pid" "$evidence"
}

doctor() {
  local evidence=$1
  [[ -n "$evidence" && -d "$evidence" ]] || fail "evidence directory is missing"
  load_env "$evidence"
  kill -0 "$CGAH_PID" 2>/dev/null || fail "pid $CGAH_PID is not running"
  same_server "$CGAH_PID" "$CGAGENTHARNESS_HOME" "$CGAH_BIN" || fail "pid is not the recorded server"
  listener_owned "$CGAH_PID" "$CGAH_PORT" || fail "pid does not own $CGAH_PORT"
  local live_sha live_bin version
  live_sha=$(git -C "$CGAH_REPO" rev-parse HEAD)
  [[ "$live_sha" == "$CGAH_SOURCE_SHA" ]] || fail "checkout SHA changed"
  live_bin=$(file_sha256 "$CGAH_BIN")
  [[ "$live_bin" == "$CGAH_BIN_SHA256" ]] || fail "binary bytes changed"
  version=$(version_of "$CGAH_BIN")
  status_body=$(curl --noproxy '*' --cacert "$CGAGENTHARNESS_HOME/public-certificate.pem" -fsS "$CGAH_URL/api/status")
  printf '%s' "$status_body" | status_ok closed "$version" \
    || printf '%s' "$status_body" | status_ok open "$version" \
    || fail "status is not the recorded build"
  if [[ -f "$CGAGENTHARNESS_HOME/cli-session.json" ]]; then
    CGAGENTHARNESS_HOME="$CGAGENTHARNESS_HOME" "$CGAH_BIN" account --url "$CGAH_URL" whoami \
      | python3 -c 'import json,sys; d=json.load(sys.stdin); raise SystemExit(0 if d.get("username")=="admin" else 1)' \
      || fail "whoami did not report admin"
  else
    [[ -s "$CGAGENTHARNESS_HOME/setup-code" ]] || fail "no setup code and no CLI session"
    curl --noproxy '*' --cacert "$CGAGENTHARNESS_HOME/public-certificate.pem" -fsS "$CGAH_URL/api/auth/setup-status" \
      | python3 -c 'import json,sys; d=json.load(sys.stdin); raise SystemExit(0 if d.get("setup_code") is True and d.get("enabled") is True else 1)' \
      || fail "setup code is not active"
  fi
  if [[ -e "$CGAH_USER_HOME/.CGagentHarness" ]]; then
    fail "server wrote the scratch HOME; CGAGENTHARNESS_HOME was ignored"
  fi
  printf 'doctor ok pid %s port %s sha %s\n' "$CGAH_PID" "$CGAH_PORT" "$live_sha"
}

account() {
  local evidence=$1
  [[ -n "$evidence" && -d "$evidence" ]] || fail "evidence directory is missing"
  load_env "$evidence"
  local code pass chat
  chat=$(curl --noproxy '*' --cacert "$CGAGENTHARNESS_HOME/public-certificate.pem" -s -o /dev/null -w '%{http_code}' -X POST "$CGAH_URL/api/chat" -H 'Content-Type: application/json' -d '{"message":"x"}')
  [[ "$chat" == "401" ]] || fail "unauthenticated chat returned $chat"
  printf '401\n' >"$evidence/chat-unauth.txt"
  code=$(cat "$CGAGENTHARNESS_HOME/setup-code")
  printf '%s\n' "$code" | CGAGENTHARNESS_HOME="$CGAGENTHARNESS_HOME" "$CGAH_BIN" account --url "$CGAH_URL" login admin >"$evidence/login.json"
  pass=$(cat "$CGAGENTHARNESS_HOME/verify-password")
  printf '%s\n%s\n' "$code" "$pass" | CGAGENTHARNESS_HOME="$CGAGENTHARNESS_HOME" "$CGAH_BIN" account --url "$CGAH_URL" password >"$evidence/password.json"
  [[ ! -e "$CGAGENTHARNESS_HOME/setup-code" ]] || fail "setup code was not removed"
  CGAGENTHARNESS_HOME="$CGAGENTHARNESS_HOME" "$CGAH_BIN" account --url "$CGAH_URL" whoami >"$evidence/whoami.json"
  python3 - "$CGAGENTHARNESS_HOME/cli-session.json" "$CGAGENTHARNESS_HOME/status.cookies" <<'PY'
import json, os, sys
session = json.load(open(sys.argv[1]))["cookie"].split("=", 1)[1]
fd = os.open(sys.argv[2], os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
with os.fdopen(fd, "w") as output:
    output.write("# Netscape HTTP Cookie File\n127.0.0.1\tFALSE\t/\tTRUE\t0\tcgagentharness_session\t" + session + "\n")
PY
  curl --noproxy '*' --cookie "$CGAGENTHARNESS_HOME/status.cookies" --cacert "$CGAGENTHARNESS_HOME/public-certificate.pem" -fsS "$CGAH_URL/api/status" >"$evidence/status.json"
  python3 - "$evidence/login.json" "$evidence/password.json" "$evidence/whoami.json" "$evidence/status.json" "$CGAGENTHARNESS_HOME" <<'PY'
import json, sys
login, password, whoami, status = [json.load(open(path)) for path in sys.argv[1:5]]
home = sys.argv[5]
if login.get("username") != "admin" or login.get("must_change_password") is not True:
    sys.exit(1)
if password.get("ok") is not True or password.get("must_change_password") is not False:
    sys.exit(1)
if whoami.get("username") != "admin" or whoami.get("must_change_password") is not False:
    sys.exit(1)
if status.get("home") != home or "status" in status:
    sys.exit(1)
PY
  if grep -F -q -e "$code" -e "$pass" "$evidence/login.json" "$evidence/password.json" "$evidence/whoami.json" "$evidence/status.json"; then
    fail "evidence contains the setup code or the password"
  fi
  printf 'account ok evidence %s\n' "$evidence"
}

cleanup() {
  local evidence=$1
  [[ -n "$evidence" && -d "$evidence" ]] || fail "evidence directory is missing"
  if [[ ! -f "$evidence/run.env" ]]; then
    printf 'cleanup: no run.env, leaving %s\n' "$evidence"
    exit 0
  fi
  load_env "$evidence"
  stop_owned "$CGAH_PID" "$CGAGENTHARNESS_HOME" "$CGAH_BIN" || fail "pid $CGAH_PID is not the recorded server; not killing it"
  if [[ -d "$CGAGENTHARNESS_HOME" ]]; then
    remove_owned "$CGAGENTHARNESS_HOME" cgah-verify-home
  fi
  if [[ -n "${CGAH_USER_HOME:-}" && -d "$CGAH_USER_HOME" ]]; then
    remove_owned "$CGAH_USER_HOME" cgah-verify-user
  fi
  if listener_owned "$CGAH_PID" "$CGAH_PORT" 2>/dev/null; then
    fail "port $CGAH_PORT is still owned by $CGAH_PID"
  fi
  umask 077
  cat >"$evidence/cleanup.txt" <<EOF
stopped_pid $CGAH_PID
removed_home $CGAGENTHARNESS_HOME
removed_user_home ${CGAH_USER_HOME:-}
evidence $evidence
EOF
  rm -f -- "$evidence/run.env"
  printf 'cleanup ok evidence %s\n' "$evidence"
}

[[ $# -eq 2 ]] || usage
case "$1" in
  launch) launch "$2" ;;
  doctor) doctor "$2" ;;
  account) account "$2" ;;
  cleanup) cleanup "$2" ;;
  *) usage ;;
esac
