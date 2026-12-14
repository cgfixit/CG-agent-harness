#!/usr/bin/env bash
# One command from a fresh clone or download to a working CGagentHarness on an
# Apple silicon Mac: Command Line Tools, then scripts/install-macos.sh (Homebrew,
# pinned Rust, Ollama, the backend build, the checksummed release app), PATH
# lines for your login shell (zsh or bash), the admin password (replaced and
# kept in your login keychain), the web allowlist
# (scripts/web-allowlist-bootstrap.sh), the /browse helper in browser/ (asks
# first), then it opens what you choose.
# Rerunning is safe: finished steps are detected and skipped. Every line is
# logged to scripts/logs/install.log; passwords and setup codes never are.
#   scripts/init.sh                      # asks as it goes (works from zsh or bash)
#   scripts/init.sh --yes --choice 3     # asks nothing; a generated admin password goes to Keychain
# Options:
#   --choice 0|1|2|3  what to open at the end: 1 the app, 2 the console in your browser
#                     (no app; served from this terminal), 3 both, 0 nothing
#   --yes             never ask; a failed optional step is skipped, a failed required one stops
#   --model TAG       also pull an Ollama model (multi-GB)   --with-gh  install GitHub CLI
#   --no-ollama       leave Ollama alone                     --app-dir DIR  app location
#   --replace-app     replace an installed app with the latest release (quit it first)
#   --trust-cert      trust the console certificate for your browser (choices 2 and 3 with the app)
#   --no-profile      do not add Homebrew and Rust PATH lines to your shell profile
#   --no-allowlist    do not grant the web allowlist
#   --web-mode allowlist|denylist  web reads: only allowed sites (default), or every
#                     public site the block list does not cover (asked when interactive)
#   --no-auto-memory  do not list the local model for automatic memory suggestions
#   --no-browse       do not install the /browse helper or set browser.sidecar
#   --reset-home      delete the previous install's home and Keychain entries first
#                     (scripts/reset-macos.sh); asks you to confirm unless --yes, never
#                     offered without this flag
# Full guide: docs/INSTALL.md ("One command: init.sh").

# Started from zsh or sh (`zsh scripts/init.sh`): rerun under bash. POSIX syntax until then.
if [ -z "${BASH_VERSION:-}" ]; then
  case ${ZSH_EVAL_CONTEXT:-} in *:file*) echo 'init.sh: run it (scripts/init.sh), do not source it' >&2; return 1 ;; esac
  exec /bin/bash "$0" "$@"
fi
# shellcheck disable=SC2317 # reached only when sourced from bash
(return 0 2>/dev/null) && { echo 'init.sh: run it (scripts/init.sh), do not source it' >&2; return 1; }
set -uo pipefail

[ "$(uname -s)" = Darwin ] || { echo 'init.sh: macOS only; elsewhere follow docs/INSTALL.md' >&2; exit 3; }
# A Terminal opened "using Rosetta" would build and install for Intel: rerun natively.
if [ "$(sysctl -n sysctl.proc_translated 2>/dev/null)" = 1 ]; then exec arch -arm64 /bin/bash "$0" "$@"; fi
[ "$(sysctl -n hw.optional.arm64 2>/dev/null)" = 1 ] || { echo 'init.sh: needs an Apple silicon Mac; on Intel follow docs/INSTALL.md' >&2; exit 3; }
[ "$(id -u)" != 0 ] || { echo 'init.sh: run as your user, not root (no sudo)' >&2; exit 3; }

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
choice='' interactive=1 trust=0 profile_opt=1 allowlist=1 ollama=1 app_dir='' replace=0
auto_memory=1 reset_home=0 browse=1 web_mode=''
install_args=()
usage() { sed -n '2,30p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; }
while [ "$#" -gt 0 ]; do
  case $1 in
    --choice) case ${2:-} in 0 | 1 | 2 | 3) choice=$2; shift ;; *) echo 'init.sh: --choice takes 0, 1, 2 or 3' >&2; exit 3 ;; esac ;;
    --yes) interactive=0 ;;
    # A value never starts with "-": `--model --yes` must not swallow --yes.
    --model) [ "$#" -ge 2 ] && [ -n "$2" ] && [ "${2#-}" = "$2" ] || { echo 'init.sh: --model needs a tag' >&2; exit 3; }; install_args+=(--model "$2"); shift ;;
    --app-dir) [ "$#" -ge 2 ] && [ -n "$2" ] && [ "${2#-}" = "$2" ] || { echo 'init.sh: --app-dir needs a directory' >&2; exit 3; }; app_dir=$2; install_args+=(--app-dir "$2"); shift ;;
    --with-gh) install_args+=(--with-gh) ;;
    --no-ollama) ollama=0; install_args+=(--no-ollama) ;;
    --replace-app) replace=1; install_args+=(--replace-app) ;;
    --trust-cert) trust=1 ;;
    --no-profile) profile_opt=0 ;;
    --no-allowlist) allowlist=0 ;;
    --web-mode) case ${2:-} in allowlist | denylist) web_mode=$2; shift ;; *) echo 'init.sh: --web-mode takes allowlist or denylist' >&2; exit 3 ;; esac ;;
    --no-auto-memory) auto_memory=0 ;;
    --no-browse) browse=0 ;;
    --reset-home) reset_home=1 ;;
    -h | --help) usage; exit 0 ;;
    *) echo "init.sh: unknown option: $1 (see --help)" >&2; exit 3 ;;
  esac
  shift
done
# No terminal to ask on (a pipe, CI): behave as --yes.
if [ "$interactive" = 1 ] && ! { : </dev/tty; } 2>/dev/null; then interactive=0; fi

# ------------------------------------------------------------------ logging
# Output reaches the terminal unchanged and scripts/logs/install.log line by
# line with a timestamp. A line that starts with \002 goes to the log only; a
# \001 ends a prompt's log line without a newline on screen. Setup codes and
# ANSI colours are stripped from the log; passwords are never printed at all.
log_dir=$root/scripts/logs
log=$log_dir/install.log
if ! mkdir -p "$log_dir" || ! chmod 700 "$log_dir"; then echo "init.sh: cannot create $log_dir" >&2; exit 3; fi
if ! (umask 077 && touch "$log") || ! chmod 600 "$log"; then echo "init.sh: cannot write $log" >&2; exit 3; fi
private=$(mktemp -d "${TMPDIR:-/tmp}/cgah-init.XXXXXX") || exit 3
mkfifo "$private/out" || exit 3
# shellcheck disable=SC2016 # perl expands its own variables.
/usr/bin/perl -MPOSIX=strftime -e '
  open(my $log, ">>", $ARGV[0]) or die "init.sh: cannot write $ARGV[0]: $!\n";
  sub logline {
    my $l = shift;
    $l =~ s/.*\r(?=.)//s;                    # progress bars: keep the last frame
    $l =~ s/\e\[[0-9;?]*[A-Za-z]//g;         # colours
    $l =~ s/(setup code\s+)[^\s;,.]+/$1<redacted>/gi;
    syswrite($log, strftime("%Y-%m-%d %H:%M:%S ", localtime) . $l . "\n");
  }
  my ($buf, $shown) = ("", 0);
  while (sysread(STDIN, my $chunk, 8192)) {
    $buf .= $chunk;
    while ($buf =~ s/^([^\n\001]*)([\n\001])//) {
      my ($line, $end) = ($1, $2);
      my $quiet = $line =~ s/^\002//;
      syswrite(STDOUT, substr($line, $shown) . ($end eq "\n" ? "\n" : "")) unless $quiet;
      $shown = 0;
      logline($line);
    }
    if (length($buf) > $shown && substr($buf, 0, 1) ne "\002") { syswrite(STDOUT, substr($buf, $shown)); $shown = length($buf); }
  }
  logline($buf) if length($buf);
' "$log" <"$private/out" &
logger=$!
exec 3>&1 4>&2 >"$private/out" 2>&1

server_pid='' signed_in=0 origin='' bin='' app_path='' guessed=0 failures=0
finish() {
  local rc=$?
  close_server
  # Back to the terminal; the logger sees end of input, writes its last line and exits.
  exec 1>&3 2>&4
  (sleep 5; kill "$logger" 2>/dev/null) </dev/null >/dev/null 2>&1 3>&- 4>&- &
  local watchdog=$!
  wait "$logger" 2>/dev/null
  kill "$watchdog" 2>/dev/null
  rm -rf "$private"
  exit "$rc"
}
trap finish EXIT
trap 'exit 130' INT TERM

say() { printf '==> %s\n' "$*"; }
warn() { printf 'init: warning: %s\n' "$*"; }
note() { printf '\002%s\n' "$*"; }
# ask "question" default: the answer lands in REPLY (logged); --yes takes the default.
ask() {
  if [ "$interactive" = 0 ]; then REPLY=${2:-}; note "asked: $1 -> ${REPLY:-<empty>} (--yes)"; return; fi
  printf '%s \001' "$1"
  IFS= read -r REPLY </dev/tty || REPLY=''
  [ -n "$REPLY" ] || REPLY=${2:-}
  note "answer: ${REPLY:-<empty>}"
}
# Hidden input; never logged.
ask_secret() {
  printf '%s \001' "$1"
  IFS= read -r -s REPLY </dev/tty || REPLY=''
  printf '\n' >/dev/tty
  note 'answer: <hidden>'
}

# -------------------------------------------------------------- step runner
# A step returns PRESENT when its work was already done (summary "ok") and SKIP
# when it did not apply or an option turned it off (summary "skipped").
PRESENT=98 SKIP=99
step_names=() step_states=()
record() { step_names+=("$1"); step_states+=("$2"); }
# step NAME required|optional FUNCTION: run it; on failure retry, skip or stop.
step() {
  local name=$1 kind=$2 fn=$3 rc started
  while :; do
    printf '\n'
    say "[$name]"
    started=$SECONDS
    "$fn"
    rc=$?
    case $rc in
      0) say "[$name] done ($((SECONDS - started))s)"; record "$name" 'done'; return 0 ;;
      "$PRESENT") record "$name" ok; return 0 ;;
      "$SKIP") record "$name" skipped; return 0 ;;
    esac
    warn "[$name] failed (exit $rc); the lines above say why, and $log keeps them"
    if [ "$interactive" = 1 ]; then
      ask "Retry, skip or quit? [r/s/q]" r
      case $REPLY in [Rr]*) continue ;; [Ss]*) record "$name" SKIPPED; return 0 ;; *) record "$name" FAILED; exit "$rc" ;; esac
    fi
    record "$name" FAILED
    [ "$kind" = optional ] && return 0
    exit "$rc"
  done
}
summary() {
  local i
  printf '\n'
  say 'Summary (ok: already set up; skipped: not needed or turned off; SKIPPED: failed, then skipped at the prompt)'
  for i in "${!step_names[@]}"; do printf '    %-8s %s\n' "${step_states[$i]}" "${step_names[$i]}"; done
  say "log: $log"
}

# ------------------------------------------------------------------ helpers
clt_ok() { xcode-select -p >/dev/null 2>&1 && xcrun clang --version >/dev/null 2>&1; }
port_open() { (exec 5<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null; } # DevSkim: ignore DS162092 because the harness listens on loopback only.
free_port() {
  local p=$1
  while [ "$p" -lt $(($1 + 100)) ]; do
    port_open "$p" || { echo "$p"; return 0; }
    p=$((p + 1))
  done
  return 1
}
app_backends() { pgrep -u "$(id -u)" -f '/Contents/MacOS/cgagentharness desktop$' || true; }
# The shell or its backend, the same test install-macos.sh uses before replacing the app.
app_running() { pgrep -u "$(id -u)" -f '/Contents/MacOS/(cgagentharness desktop$|cg-agent-harness-desktop( |$))' >/dev/null 2>&1; }
# What the public setup-status route says admin's first credential is: code,
# default, none, or unknown (an old curl without TLS 1.3, or no reply).
first_credential() {
  local status
  set --
  case $origin in
    https:*) cli tls certificate >"$private/cert.pem" 2>/dev/null && set -- --cacert "$private/cert.pem" ;;
  esac
  status=$(curl --noproxy '*' --silent --max-time 5 "$@" "$origin/api/auth/setup-status" 2>/dev/null) || status=''
  case $status in
    *'"setup_code":true'*) echo code ;;
    *'"default_password":true'*) echo default ;;
    *'"setup_code":false'*) echo none ;;
    *) echo unknown ;;
  esac
}
find_app() {
  local d
  for d in ${app_dir:+"$app_dir"} /Applications "$HOME/Applications"; do
    if [ -x "$d/CG Agent Harness.app/Contents/MacOS/cg-agent-harness-desktop" ]; then app_path="$d/CG Agent Harness.app"; return 0; fi
  done
  app_path=''
  return 1
}
# 3>&- 4>&-: fds 3 and 4 hold the original terminal (or a CI step's pipe). A
# child that outlives init.sh, such as the app or Ollama started by open, must
# not inherit them, or whoever reads that pipe waits for it.
start_macos() { CGAH_APP=${app_dir:+$app_path} bash "$root/scripts/start-macos.sh" "$@" 3>&- 4>&-; }
cli() { CGAGENTHARNESS_HOME=$home "$bin" "$@"; }
# The reply (no secrets) says whether admin still has to replace its first password.
# Every failure counts toward the lockout cap below (five lock the account).
login_as_admin() {
  printf '%s\n' "$1" | cli account --url "$origin" login admin >"$private/login.json" 2>"$private/cli.err" && return 0
  failures=$((failures + 1))
  return 1
}
must_replace() { grep -q '"must_change_password": *true' "$private/login.json" 2>/dev/null; }
kc_get() { security find-generic-password -a admin -s "$kc_service" -w 2>/dev/null; }
# Store a password through stdin (never argv), then read it back: only an exact
# copy counts, and a wrong one is removed.
kc_put() {
  local escaped service
  escaped=$(printf '%s' "$1" | sed 's/[\\"]/\\&/g')
  service=$(printf '%s' "$kc_service" | sed 's/[\\"]/\\&/g')
  printf 'add-generic-password -U -a admin -s "%s" -l "CG Agent Harness admin password" -w "%s"\n' "$service" "$escaped" | security -i >/dev/null 2>&1
  [ "$(kc_get)" = "$1" ] && return 0
  security delete-generic-password -a admin -s "$kc_service" >/dev/null 2>&1
  return 1
}
# Finite input: with SIGPIPE ignored (CI runners, some launchers), BSD tr keeps
# reading an endless /dev/urandom after head exits, and this never returns.
generate_password() { head -c 1024 /dev/urandom | LC_ALL=C tr -dc 'A-Za-z0-9' 2>/dev/null | head -c 24 || true; }

# -------------------------------------------------------------------- steps
step_preflight() {
  local version login_shell
  version=$(sw_vers -productVersion)
  say "macOS $version on Apple silicon; clone $root"
  [ "${version%%.*}" -ge 14 ] || [ "$ollama" = 0 ] || warn "Ollama needs macOS 14 or newer; the install step will stop unless you rerun with --no-ollama"
  login_shell=$(dscl . -read "/Users/$(id -un)" UserShell 2>/dev/null | awk '{print $2}')
  login_shell=${login_shell:-${SHELL:-/bin/zsh}}
  case ${login_shell##*/} in
    zsh) profile=$HOME/.zprofile env_files="$HOME/.zshenv $HOME/.zprofile $HOME/.zshrc" ;;
    bash)
      # bash reads only the first of these that exists; never shadow ~/.profile.
      profile=$HOME/.bash_profile
      [ -f "$profile" ] || [ ! -f "$HOME/.profile" ] || profile=$HOME/.profile
      env_files="$profile $HOME/.bashrc $HOME/.profile" ;;
    *) profile='' env_files='' ;;
  esac
  say "login shell: $login_shell${profile:+ (profile $profile)}"
  curl --silent --head --max-time 10 -o /dev/null https://github.com || warn 'github.com did not answer; downloads will fail until the network works'
  local free_gb
  free_gb=$(df -g "$HOME" | awk 'NR==2 {print $4}')
  [ "${free_gb:-99}" -ge 15 ] || warn "only ${free_gb} GB free in your home volume; the build and app need about 10 GB, a model far more"
}

step_developer_tools() {
  local waited=0
  if clt_ok; then say "Command Line Tools: $(xcode-select -p)"; return "$PRESENT"; fi
  if xcode-select -p >/dev/null 2>&1; then
    warn "developer tools at $(xcode-select -p) are selected but clang does not run; scripts/install-macos.sh prints the fix"
    return 1
  fi
  say 'installing the Command Line Tools: finish the macOS dialog (git and clang come with them)'
  xcode-select --install 2>&1 || true
  until clt_ok; do
    [ "$waited" -lt 2700 ] || { warn 'the Command Line Tools did not finish within 45 minutes'; return 1; }
    sleep 10
    waited=$((waited + 10))
    [ $((waited % 60)) != 0 ] || say "waiting for the Command Line Tools dialog ($((waited / 60)) min)"
  done
  say "Command Line Tools: $(xcode-select -p)"
}

step_checkout() {
  # -e, not -d: a linked worktree or submodule has a .git file.
  if [ ! -e "$root/.git" ]; then say 'downloaded copy (no git); nothing to set up'; return "$SKIP"; fi
  bash "$root/scripts/ensure-githooks.sh"
  say "checkout: $(git -C "$root" log -1 --format='%h %s' 2>/dev/null)"
}

step_install() {
  local rc args=(${install_args[@]+"${install_args[@]}"})
  # --check passes with an app installed, so --replace-app always runs the installer.
  if [ "$replace" = 0 ]; then
    # Keep a copy of the inventory: it names a newer release when there is one.
    bash "$root/scripts/install-macos.sh" --check ${install_args[@]+"${install_args[@]}"} | tee "$private/check.out"
    rc=${PIPESTATUS[0]}
    case $rc in
      0)
        # A working app is only swapped on request: offer it here, never under --yes.
        if [ "$interactive" = 0 ] || ! grep -q 'the latest release is' "$private/check.out"; then
          say 'already installed; nothing to do (--replace-app updates the app)'
          return "$PRESENT"
        fi
        ask 'Update the app to the latest release now? Its home and data are kept. [Y/n]' y
        case $REPLY in [Nn]*) say 'keeping the installed app (--replace-app updates it later)'; return "$PRESENT" ;; esac
        # The tools and backend just passed --check; only the app changes.
        args+=(--replace-app --no-build) ;;
      1) ;;
      *) return "$rc" ;;
    esac
  fi
  bash "$root/scripts/install-macos.sh" ${args[@]+"${args[@]}"}
  rc=$?
  if [ "$rc" != 0 ] && app_running; then
    # The installer never replaces a running app. Offer to quit it, then retry once.
    [ "$interactive" = 1 ] || { warn 'the app is running: quit it (Cmd-Q) and rerun; --yes never quits it for you'; return "$rc"; }
    ask 'The app is running and must quit before it is replaced. Quit it now? [Y/n]' y
    case $REPLY in [Nn]*) return "$rc" ;; esac
    osascript -e 'quit app "CG Agent Harness"' || return "$rc"
    # Its backend flushes and stops after the window closes; wait for both.
    for _ in $(seq 1 60); do app_running || break; sleep 0.5; done
    if app_running; then warn 'the app is still running; quit it and choose retry'; return "$rc"; fi
    bash "$root/scripts/install-macos.sh" ${args[@]+"${args[@]}"} || return $?
  elif [ "$rc" != 0 ]; then
    return "$rc"
  fi
  bash "$root/scripts/install-macos.sh" --check ${install_args[@]+"${install_args[@]}"}
}

# Add a line to a file once, under a marker comment.
add_line() {
  printf '\n# Added by CG-agent-harness scripts/init.sh\n%s\n' "$2" >>"$1" && say "added to $1: $2"
}
step_shell_profile() {
  local f added=0 has
  [ "$profile_opt" = 1 ] || { say 'skipped (--no-profile)'; return "$SKIP"; }
  [ -n "$profile" ] || { warn 'your login shell is not zsh or bash; add Homebrew and ~/.cargo/bin to its PATH yourself'; return "$SKIP"; }
  if [ -x /opt/homebrew/bin/brew ]; then
    has=0
    # shellcheck disable=SC2086 # env_files is a list of paths without spaces in $HOME's own name.
    for f in $env_files; do grep -qs 'brew shellenv' "$f" && has=1; done
    # shellcheck disable=SC2016 # the profile expands it, not this script.
    [ "$has" = 1 ] || { add_line "$profile" 'eval "$(/opt/homebrew/bin/brew shellenv)"'; added=1; }
  fi
  if [ -f "$HOME/.cargo/env" ]; then
    has=0
    # shellcheck disable=SC2086
    for f in $env_files; do grep -qs '\.cargo/env' "$f" && has=1; done
    # shellcheck disable=SC2016
    [ "$has" = 1 ] || { add_line "$profile" '. "$HOME/.cargo/env"'; added=1; }
  fi
  if [ "$added" = 0 ]; then say "Homebrew and Rust are already on your login shell's PATH"; return "$PRESENT"; fi
  say 'open a new Terminal window to pick these up'
}

# The console origin a server process listens on, the same classification as
# start-macos.sh: one plain-HTTP request per loopback listener; 200 is a
# legacy-HTTP console, a reply that is not HTTP is the TLS console, anything
# else is the private MCP gateway. curl reports no status (000) for a refused
# connection (exit 7) or a stalled one (exit 28) too; those ports are skipped.
listener_origin() {
  local p code rc
  for p in $(lsof -nP -a -p "$1" -iTCP@127.0.0.1 -sTCP:LISTEN -Fn 2>/dev/null | sed -n 's/^n127\.0\.0\.1:\([0-9]*\)$/\1/p' || true); do # DevSkim: ignore DS162092 because only loopback listeners of the home-owning pid are read.
    rc=0
    code=$(curl --noproxy '*' --silent --max-time 3 -o /dev/null -w '%{http_code}' "http://127.0.0.1:$p/api/status") || rc=$? # DevSkim: ignore DS137138,DS162092 because this only classifies a loopback listener.
    case $code:$rc in
      200:*) echo "http://127.0.0.1:$p"; return 0 ;; # DevSkim: ignore DS137138,DS162092 because a legacy-HTTP home serves plain HTTP on loopback.
      000:7 | 000:28) ;;
      000:*) echo "https://127.0.0.1:$p"; return 0 ;; # DevSkim: ignore DS162092 because the console listens on loopback only.
    esac
  done
  return 1
}
# The app's backend when it runs; a `serve` of yours that already owns the home
# (it keeps running); otherwise a private server on a free port, stopped again
# when setup is done. Sets origin.
open_server() {
  local holder holder_cmd port code
  [ -z "$origin" ] || return 0
  if [ -n "$(app_backends)" ]; then
    origin=$(start_macos --no-ollama --no-browser 2>&1 | sed -n 's|^CGagentHarness console: \(.*\)/$|\1|p' | tail -n1)
    [ -n "$origin" ] || { warn 'the app is running, but its console address was not found'; return 1; }
    say "using the running app's backend at $origin"
    return 0
  fi
  holder=$(lsof -t -- "$home/.server.lock" 2>/dev/null | head -n1 || true)
  if [ -n "$holder" ]; then
    holder_cmd=$(ps -o command= -p "$holder" 2>/dev/null || true)
    # Only your own console server: a certificate renew or another user's process is not one.
    case $holder_cmd in
      *cgagentharness\ serve | *cgagentharness\ serve\ *)
        if [ "$(ps -o uid= -p "$holder" 2>/dev/null | tr -d ' ')" = "$(id -u)" ] && origin=$(listener_origin "$holder"); then
          say "using the server pid $holder already runs on this home at $origin; it keeps running afterwards"
          return 0
        fi
        origin='' ;;
    esac
    warn "$home is owned by pid $holder (${holder_cmd:-unknown}), and it is not a console server of yours that answers; quit it, then retry"
    return 1
  fi
  port=$(free_port 8790) || { warn 'no free loopback port in 8790-8889'; return 1; }
  # Its output can name the setup code file; keep it out of the log.
  CGAGENTHARNESS_HOME=$home "$bin" serve --port "$port" >"$private/serve.out" 2>&1 3>&- 4>&- &
  server_pid=$!
  for _ in $(seq 1 120); do
    kill -0 "$server_pid" 2>/dev/null || { server_pid=''; warn 'the backend stopped during startup:'; grep -v -i 'setup code' "$private/serve.out" | tail -n 5; return 1; }
    port_open "$port" && break
    sleep 0.5
  done
  port_open "$port" || { warn "the backend did not listen on $port"; return 1; }
  # Plain HTTP answers 200 only on a legacy-HTTP home; a TLS listener gives no HTTP reply.
  code=$(curl --noproxy '*' --silent --max-time 3 -o /dev/null -w '%{http_code}' "http://127.0.0.1:$port/api/status" || true) # DevSkim: ignore DS137138,DS162092 because this only classifies a loopback listener.
  if [ "$code" = 200 ]; then origin="http://127.0.0.1:$port"; else origin="https://127.0.0.1:$port"; fi # DevSkim: ignore DS137138,DS162092 because a legacy-HTTP home serves plain HTTP on loopback.
  say "started a private setup server at $origin"
}
close_server() {
  if [ "$signed_in" = 1 ]; then cli account --url "$origin" logout >/dev/null 2>&1; signed_in=0; fi
  if [ -n "$server_pid" ]; then
    kill "$server_pid" 2>/dev/null
    wait "$server_pid" 2>/dev/null
    server_pid=''
    origin=''
  fi
}

step_admin_password() {
  local current='' fresh=0 stored='' new='' generated=0 code_file kind
  home=${CGAGENTHARNESS_HOME:-$HOME/.CGagentHarness}
  find_app
  # The app's own backend will own this home, so it seeds it; the clone build
  # (often newer than the release app) only when no app is installed.
  if [ -n "$app_path" ] && [ -x "$app_path/Contents/MacOS/cgagentharness" ]; then bin=$app_path/Contents/MacOS/cgagentharness
  elif [ -x "$root/target/release/cgagentharness" ]; then bin=$root/target/release/cgagentharness
  else warn 'no backend binary: rerun after the install step succeeds'; return 1; fi
  open_server || return 1
  mkdir -p "$home"
  kc_service="CGagentHarness admin ($(cd "$home" && pwd -P))"
  code_file=$home/setup-code
  stored=$(kc_get || true)
  kind=$(first_credential)
  note "first credential reported by setup-status: $kind"
  # Five failed sign-ins lock the account, so ask the server first and try
  # only the credential it names; automatic guesses run once per init.sh run.
  if [ "$kind" = code ] && [ -s "$code_file" ] && login_as_admin "$(cat "$code_file")"; then
    current=$(cat "$code_file")
  elif [ "$kind" = default ] && login_as_admin admin; then
    current='admin'
  elif [ "$kind" != code ] && [ "$kind" != default ] && [ -n "$stored" ] && [ "$guessed" = 0 ] && login_as_admin "$stored"; then
    current=$stored
    say 'signed in with the admin password from your login keychain'
  elif [ "$kind" = unknown ] && [ "$guessed" = 0 ] && [ -s "$code_file" ] && login_as_admin "$(cat "$code_file")"; then
    current=$(cat "$code_file")
  else
    [ "$kind" = code ] || [ "$kind" = default ] || [ -z "$stored" ] || [ "$guessed" = 1 ] || warn 'the admin password saved in your login keychain no longer works'
    guessed=1
    while [ "$interactive" = 1 ] && [ "$failures" -lt 4 ]; do
      ask_secret 'Current admin password (Enter to skip sign-in):'
      [ -n "$REPLY" ] || break
      if login_as_admin "$REPLY"; then current=$REPLY; break; fi
      warn "$(cat "$private/cli.err")"
      # A lock is a backoff (seconds, doubling to 15 minutes); more tries extend it.
      if grep -q AUTH_ACCOUNT_LOCKED "$private/cli.err"; then warn 'admin is locked for a while after failed sign-ins; wait a few minutes, then rerun'; break; fi
    done
    [ "$failures" -lt 4 ] || warn 'stopping before the account locks (five failed sign-ins); wait, then rerun'
    guessed=1
    [ -n "$current" ] || { warn 'admin is not signed in, so the allowlist step will be skipped'; return 1; }
    # A first password is replaced (and saved) below; offer only a real one.
    if [ "$current" != "$stored" ] && ! must_replace; then
      ask 'Save this admin password in your login keychain? [Y/n]' y
      case $REPLY in
        [Nn]*) ;;
        *) if kc_put "$current"; then say "saved in your login keychain ($kc_service)"; else warn 'Keychain did not accept it'; fi ;;
      esac
    fi
  fi
  signed_in=1
  must_replace && fresh=1
  if [ "$fresh" = 0 ]; then say 'admin already has its own password; nothing to replace'; return 0; fi

  say 'admin still has its first password; replacing it now (it allows nothing else until replaced)'
  if [ "$interactive" = 1 ]; then
    while :; do
      ask_secret 'New admin password (12+ characters; Enter to generate one and keep it in Keychain):'
      [ -n "$REPLY" ] || break
      [ "${#REPLY}" -ge 12 ] || { warn 'use at least 12 characters'; continue; }
      # The server refuses the current credential (the setup code) as the new one.
      [ "$REPLY" != "$current" ] || { warn 'choose a password other than the current one'; continue; }
      new=$REPLY
      ask_secret 'Type it again:'
      [ "$REPLY" = "$new" ] && break
      warn 'the two entries differ'
      new=''
    done
  fi
  if [ -z "$new" ]; then new=$(generate_password) generated=1; fi
  [ "${#new}" -ge 12 ] || { warn 'could not generate a password'; return 1; }
  # Keychain first: a generated password nobody has seen must never be lost.
  if ! kc_put "$new"; then
    if [ "$generated" = 1 ]; then
      warn 'Keychain refused the new password (is the login keychain locked? run: security unlock-keychain); admin was not changed'
      return 1
    fi
    warn 'Keychain refused the new password; it is still set, so keep it somewhere safe'
  fi
  if ! printf '%s\n%s\n' "$current" "$new" | cli account --url "$origin" password >/dev/null 2>"$private/cli.err"; then
    warn "$(cat "$private/cli.err")"
    # The CLI can fail after the server committed the change: ask the server
    # which password it accepts before touching the only saved copy. A refused
    # change can still sign in with "$new" when it is the current setup code
    # typed another way, so only an account that no longer must replace counts.
    if login_as_admin "$new"; then
      signed_in=1
      if ! must_replace; then
        say 'admin password replaced (the CLI reported an error afterwards) and saved in your login keychain'
        return 0
      fi
    fi
    security delete-generic-password -a admin -s "$kc_service" >/dev/null 2>&1
    [ -z "$stored" ] || kc_put "$stored" || true
    return 1
  fi
  # The replacement ends every session, this one included.
  signed_in=0
  login_as_admin "$new" || { warn "$(cat "$private/cli.err")"; return 1; }
  signed_in=1
  say "admin password replaced and saved in your login keychain as \"CG Agent Harness admin password\""
  say "read it back with: security find-generic-password -a admin -s '$kc_service' -w"
}

step_web_allowlist() {
  local rc
  if [ "$allowlist" != 1 ]; then
    say 'skipped (--no-allowlist)'
    # The mode is its own choice: --web-mode still applies without the starter list.
    [ -n "$web_mode" ] || return "$SKIP"
    [ "$signed_in" = 1 ] || { warn "the CLI is not signed in as admin; --web-mode $web_mode was not applied"; return 1; }
    step_web_mode
    return
  fi
  [ "$signed_in" = 1 ] || { warn 'the CLI is not signed in as admin'; return 1; }
  CGAGENTHARNESS_HOME=$home CGAH_BIN=$bin CGAH_URL=$origin bash "$root/scripts/web-allowlist-bootstrap.sh"
  rc=$?
  [ "$rc" != 4 ] || warn 'raise web.max_rules in the home config.yaml, restart, and rerun'
  if [ "$rc" != 0 ]; then
    [ -z "$web_mode" ] || warn "--web-mode $web_mode was not applied"
    return "$rc"
  fi
  step_web_mode
}

# Allowlist mode reads only allowed sites; denylist mode reads every public site
# the block list does not cover. Blocks and private-address refusals hold in
# both, and /browse grants its own origins per task under the same block list.
# A rerun keeps the current mode unless --web-mode or the answer changes it.
step_web_mode() {
  local current want
  current=$(cli web --url "$origin" status 2>/dev/null | python3 -I -c 'import json, sys; print(json.load(sys.stdin).get("mode", ""))' 2>/dev/null) || current=''
  case $current in allowlist | denylist) ;; *) warn 'could not read the web mode; it is unchanged'; return 1 ;; esac
  want=${web_mode:-$current}
  if [ -z "$web_mode" ] && [ "$interactive" = 1 ]; then
    ask "Web reads: 1 allowlist (only allowed sites) or 2 block list (every public site you have not blocked)? [$([ "$current" = denylist ] && echo 2 || echo 1)]" "$([ "$current" = denylist ] && echo 2 || echo 1)"
    # Only these exact answers switch: "default" or "don't change" must never
    # widen reads to every public site.
    case $(printf '%s' "$REPLY" | tr '[:upper:]' '[:lower:]') in
      1 | a | allow | allowlist | 'allow list') want=allowlist ;;
      2 | b | block | blocklist | 'block list' | deny | denylist) want=denylist ;;
      *) say "keeping $current mode (answer 1 or 2 to choose)"; want=$current ;;
    esac
  fi
  if [ "$want" = "$current" ]; then say "web mode: $current"; return 0; fi
  if [ "$want" = denylist ]; then
    cli web --url "$origin" mode denylist --confirm >/dev/null || return 1
  else
    cli web --url "$origin" mode allowlist >/dev/null || return 1
  fi
  say "web mode: $want (change it later with /web mode in the console)"
}

# A previous install's home (accounts, sessions, memory, logs) and its Keychain
# entries go only on request, through scripts/reset-macos.sh: it shows what it
# would remove and refuses while the app or a server holds the home. Only with
# --reset-home, so a routine rerun never offers it. The app itself stays;
# ~/.CyClaw is another project.
step_previous_install() {
  local target=${CGAGENTHARNESS_HOME:-$HOME/.CGagentHarness}
  if [ ! -f "$target/config.yaml" ] && [ ! -f "$target/harness.json" ]; then
    say "no previous install at $target"
    return "$SKIP"
  fi
  [ "$reset_home" = 1 ] || { say "keeping the previous install at $target (--reset-home deletes it)"; return "$SKIP"; }
  if [ "$interactive" = 1 ]; then
    ask "A previous install's home is at $target. Delete it and its Keychain entries for a fresh start? Accounts, sessions, memory and logs go with it. [y/N]" n
    case $REPLY in [Yy]*) ;; *) say "keeping $target"; return "$SKIP" ;; esac
  fi
  CGAGENTHARNESS_HOME=$target bash "$root/scripts/reset-macos.sh" || return 1
  if [ "$interactive" = 1 ]; then
    ask 'Type DELETE to remove everything listed above (anything else keeps it):' ''
    [ "$REPLY" = DELETE ] || { say "keeping $target"; return "$SKIP"; }
  fi
  CGAGENTHARNESS_HOME=$target bash "$root/scripts/reset-macos.sh" --yes
}

# Automatic memory drafts proposals (each still needs your approval) only for
# model/mode pairs in structured_memory.suggestion_supported; a missing list
# allows none. A home seeded before that key existed has no list, so offer the
# local model: models.local_llm.model, plus the selected model when Ollama has it
# (the memory model is the selected local model, else the configured one). One
# line goes under structured_memory: after a backup, so comments stay.
valid_tag() { [[ $1 =~ ^[A-Za-z0-9][A-Za-z0-9._:/@+-]*$ ]]; }
step_auto_memory() {
  local cfg configured selected models=() m entries='' indent line mode tmp n
  [ "$auto_memory" = 1 ] || { say 'skipped (--no-auto-memory)'; return "$SKIP"; }
  cfg=${home:-${CGAGENTHARNESS_HOME:-$HOME/.CGagentHarness}}/config.yaml
  if [ ! -f "$cfg" ] || [ -L "$cfg" ]; then warn "no regular config.yaml at $cfg yet: start the app or console once, then rerun"; return 1; fi
  if grep -Eq '^[[:space:]]+suggestion_supported:' "$cfg"; then
    say 'automatic memory already lists its models (structured_memory.suggestion_supported)'
    return "$PRESENT"
  fi
  n=$(grep -Ec '^structured_memory:[[:space:]]*(#.*)?$' "$cfg")
  configured=$(awk '
    /^[^[:space:]#]/ { top = ($0 ~ /^models:/); inlocal = 0 }
    top && /^  local_llm:/ { inlocal = 1; next }
    top && inlocal && /^  [^[:space:]#]/ { inlocal = 0 }
    top && inlocal && /^    model:/ {
      v = $0; sub(/^    model:[[:space:]]*/, "", v); sub(/[[:space:]]+#.*$/, "", v)
      gsub(/^["\047]|["\047]$/, "", v); print v; exit
    }' "$cfg")
  if [ "$n" != 1 ] || ! valid_tag "$configured"; then
    warn "could not place the line automatically; add it under structured_memory: in $cfg yourself:"
    warn '  suggestion_supported: [{ model: "<your local model tag>", modes: [summaries, insights, both] }]'
    return 1
  fi
  models=("$configured")
  selected=$(sed -n 's/.*"selected_model"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "${cfg%/config.yaml}/harness.json" 2>/dev/null | head -n 1)
  if [ -n "$selected" ] && [ "$selected" != "$configured" ] && valid_tag "$selected" && command -v ollama >/dev/null 2>&1 &&
    ollama list 2>/dev/null | awk 'NR > 1 { print $1 }' | grep -Fxq -e "$selected" -e "$selected:latest"; then
    models+=("$selected")
  fi
  for m in "${models[@]}"; do entries="$entries${entries:+, }{ model: \"$m\", modes: [summaries, insights, both] }"; done
  ask "Let automatic memory draft proposals with ${models[*]}? You still approve each one. This adds structured_memory.suggestion_supported to $cfg and keeps a backup. [Y/n]" y
  case $REPLY in [Nn]*) say 'automatic memory stays off until a model is listed (docs/STRUCTURED_MEMORY.md)'; return "$SKIP" ;; esac
  indent=$(awk '/^structured_memory:/ { in_block = 1; next } in_block && /^[^[:space:]]/ { exit } in_block && /^[[:space:]]+[^[:space:]#]/ { match($0, /^[[:space:]]+/); print substr($0, 1, RLENGTH); exit }' "$cfg")
  line="${indent:-  }suggestion_supported: [$entries]"
  mode=$(stat -f %Lp "$cfg") || return 1
  cp -p "$cfg" "$cfg.bak-$(date +%Y%m%d%H%M%S)" || return 1
  tmp=$(mktemp "$cfg.XXXXXX") || return 1
  if ! awk -v line="$line" '{ print } !done && /^structured_memory:/ { print line; done = 1 }' "$cfg" >"$tmp" || ! chmod "$mode" "$tmp" || ! mv -f "$tmp" "$cfg"; then
    rm -f "$tmp"
    return 1
  fi
  say "listed for automatic memory: ${models[*]} (backup next to $cfg)"
  # Restart-only key: a server or app that is already running reads it at its next start.
  if [ -n "$(app_backends)" ] || { [ -n "$origin" ] && [ -z "$server_pid" ]; }; then warn 'restart the app or your server so it reads the new list'; fi
}

# /browse runs browser/sidecar.mjs with the pinned Playwright package from
# browser/node_modules and installed Google Chrome (docs/Browser-Use.md). Nothing
# else installs that package, and the shipped browser.sidecar is relative to the
# server's working directory, which is / for the app's backend. On request:
# npm ci (lockfile only, no install scripts, no browser download), then point
# the home's browser.sidecar at this clone's absolute path, after a backup.
sidecar_value() {
  awk '
    /^[^[:space:]#]/ { inb = ($0 ~ /^browser:[[:space:]]*(#.*)?$/) }
    inb && /^[[:space:]]+sidecar:/ {
      v = $0; sub(/^[[:space:]]+sidecar:[[:space:]]*/, "", v); sub(/[[:space:]]+#.*$/, "", v)
      gsub(/^["\047]|["\047]$/, "", v); print v; exit
    }' "$1"
}
# An app that bundles the sidecar finds it itself and loads Playwright from
# <home>/browser: run its `browser prepare` instead, and leave browser.sidecar alone.
locked_version() { sed -n '/"node_modules\/playwright": {/,/}/s/^ *"version": "\([^"]*\)".*/\1/p' "$1" | head -n 1; }
installed_version() { sed -n 's/^ *"version": "\([^"]*\)".*/\1/p' "$1/node_modules/playwright/package.json" 2>/dev/null | head -n 1; }
prepare_app_browser() {
  local bundle=$app_path/Contents/Resources/browser prepared want
  prepared=${home:-${CGAGENTHARNESS_HOME:-$HOME/.CGagentHarness}}/browser
  want=$(locked_version "$bundle/package-lock.json")
  [ -n "$want" ] || { warn "$bundle/package-lock.json names no playwright version; reinstall the app"; return 1; }
  if [ "$(installed_version "$prepared")" = "$want" ]; then say "Playwright $want is prepared for the app in $prepared"; return "$PRESENT"; fi
  command -v npm >/dev/null 2>&1 || { warn 'Node.js is not installed, so /browse stays unavailable: brew install node, then rerun'; return "$SKIP"; }
  ask "Prepare /browse for the app (Playwright $want from the npm registry into $prepared, no install scripts, no browser download)? [Y/n]" y
  case $REPLY in [Nn]*) say "/browse stays unavailable until you run: '$app_path/Contents/MacOS/cgagentharness' browser prepare"; return "$SKIP" ;; esac
  CGAGENTHARNESS_HOME=${prepared%/browser} "$app_path/Contents/MacOS/cgagentharness" browser prepare 3>&- 4>&-
}
step_browse_helper() {
  local dir=$root/browser sidecar want have cfg current has line indent n mode tmp node_bin installed=0
  [ "$browse" = 1 ] || { say 'skipped (--no-browse)'; return "$SKIP"; }
  [ -d '/Applications/Google Chrome.app' ] || [ -d "$HOME/Applications/Google Chrome.app" ] ||
    warn '/browse also needs Google Chrome; Playwright drives the installed Chrome and downloads no browser'
  find_app
  if [ -n "$app_path" ] && [ -f "$app_path/Contents/Resources/browser/sidecar.mjs" ]; then prepare_app_browser; return; fi
  sidecar=$dir/sidecar.mjs
  if [ ! -f "$sidecar" ] || [ ! -f "$dir/package-lock.json" ]; then warn "no $sidecar here; /browse stays unavailable"; return "$SKIP"; fi
  want=$(locked_version "$dir/package-lock.json")
  have=$(installed_version "$dir")
  [ -n "$want" ] || { warn "browser/package-lock.json names no playwright version"; return 1; }
  if [ "$have" = "$want" ]; then
    say "Playwright $want is installed in $dir"
  else
    node_bin=$(command -v node || true)
    if [ -z "$node_bin" ] || ! command -v npm >/dev/null 2>&1; then
      warn 'Node.js is not installed, so /browse stays unavailable: brew install node, then rerun'
      return "$SKIP"
    fi
    # The app's backend looks for node only in these directories (desktop/src/backend.rs).
    case ${node_bin%/*} in
      /opt/homebrew/bin | /usr/local/bin | /usr/bin) ;;
      *) warn "node is at $node_bin; the app finds node only in /opt/homebrew/bin, /usr/local/bin or /usr/bin" ;;
    esac
    ask "Install the /browse helper (Playwright $want from the npm registry, no install scripts, no browser download) into $dir? [Y/n]" y
    case $REPLY in [Nn]*) say "/browse stays unavailable until you run: cd $dir && PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD=1 npm ci --ignore-scripts"; return "$SKIP" ;; esac
    (cd "$dir" && PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD=1 npm ci --ignore-scripts --no-audit --no-fund) || return 1
    have=$(installed_version "$dir")
    [ "$have" = "$want" ] || { warn "npm ci finished, but browser/node_modules has Playwright ${have:-none}, not $want"; return 1; }
    say "installed Playwright $want in $dir"
    installed=1
  fi
  cfg=${home:-${CGAGENTHARNESS_HOME:-$HOME/.CGagentHarness}}/config.yaml
  if [ ! -f "$cfg" ] || [ -L "$cfg" ]; then warn "no regular config.yaml at $cfg yet: start the app or console once, then rerun"; return 1; fi
  current=$(sidecar_value "$cfg")
  if [ "$current" = "$sidecar" ]; then
    say "browser.sidecar already points at $sidecar"
    [ "$installed" = 1 ] && return 0
    return "$PRESENT"
  fi
  # Only the shipped relative value, a missing key or an absolute path that no
  # longer exists (a moved clone) is replaced; any other choice is the operator's.
  case $current in
    '' | browser/sidecar.mjs) ;;
    /*) [ ! -e "$current" ] || { say "keeping browser.sidecar: $current (set it to $sidecar to use this clone)"; return "$PRESENT"; } ;;
    *) warn "browser.sidecar is $current, relative to the server's working directory; the app needs $sidecar"; return 1 ;;
  esac
  case $sidecar in *'"'* | *\\* | *$'\n'*) warn "set browser.sidecar in $cfg to $sidecar yourself (the path needs YAML escaping)"; return 1 ;; esac
  n=$(grep -Ec '^browser:[[:space:]]*(#.*)?$' "$cfg")
  [ "$n" = 1 ] || { warn "could not find one browser: section in $cfg; set browser.sidecar to \"$sidecar\" yourself"; return 1; }
  has=$(awk '/^[^[:space:]#]/ { inb = ($0 ~ /^browser:[[:space:]]*(#.*)?$/) } inb && /^[[:space:]]+sidecar:/ { print 1; exit }' "$cfg")
  ask "Point browser.sidecar in $cfg at $sidecar so the app and console find it? A backup is kept. [Y/n]" y
  case $REPLY in [Nn]*) say "keeping browser.sidecar: ${current:-unset}"; return "$SKIP" ;; esac
  indent=$(awk '/^browser:/ { in_block = 1; next } in_block && /^[^[:space:]]/ { exit } in_block && /^[[:space:]]+[^[:space:]#]/ { match($0, /^[[:space:]]+/); print substr($0, 1, RLENGTH); exit }' "$cfg")
  line="${indent:-  }sidecar: \"$sidecar\""
  mode=$(stat -f %Lp "$cfg") || return 1
  cp -p "$cfg" "$cfg.bak-$(date +%Y%m%d%H%M%S)" || return 1
  tmp=$(mktemp "$cfg.XXXXXX") || return 1
  if ! awk -v line="$line" -v has="$has" '
      /^[^[:space:]#]/ { inb = ($0 ~ /^browser:[[:space:]]*(#.*)?$/) }
      has && inb && !done && /^[[:space:]]+sidecar:/ { print line; done = 1; next }
      { print }
      !has && !done && /^browser:/ { print line; done = 1 }' "$cfg" >"$tmp" ||
    [ "$(sidecar_value "$tmp")" != "$sidecar" ] || ! chmod "$mode" "$tmp" || ! mv -f "$tmp" "$cfg"; then
    rm -f "$tmp"
    warn "could not update $cfg; set browser.sidecar to \"$sidecar\" yourself"
    return 1
  fi
  say "browser.sidecar now points at $sidecar (backup next to $cfg)"
  if [ -n "$(app_backends)" ] || { [ -n "$origin" ] && [ -z "$server_pid" ]; }; then warn 'restart the app or your server so it reads the new path'; fi
}

launch() {
  local c=$choice ollama_flag=() trust_flag=() port
  [ "$ollama" = 1 ] || ollama_flag=(--no-ollama)
  find_app
  if [ -z "$c" ]; then
    if [ "$interactive" = 0 ]; then c=0; else
      printf '\n'
      say 'What should open now?'
      printf '    1) the CG Agent Harness app\n'
      printf '    2) the console in your default browser, without the app (served from this terminal)\n'
      printf '    3) both: the app, and its console in your browser\n'
      printf '    0) nothing for now\n'
      ask 'Choose 1, 2, 3 or 0 [3]:' 3
      c=$REPLY
    fi
  fi
  case $c in 1 | 3) [ -n "$app_path" ] || { warn 'no app is installed; opening the console in your browser instead'; c=2; } ;; esac
  if [ "$trust" = 0 ] && [ "$interactive" = 1 ] && { [ "$c" = 3 ] || { [ "$c" = 2 ] && [ -n "$(app_backends)" ]; }; }; then
    ask 'Trust the console certificate so your browser opens it without a warning? macOS asks for your password. [y/N]' n
    case $REPLY in [Yy]*) trust=1 ;; esac
  fi
  [ "$trust" = 0 ] || trust_flag=(--trust-cert)
  printf '\n'
  case $c in
    0) say 'nothing opened. Later: scripts/start-macos.sh (or --standalone for the browser only)' ;;
    1) say 'opening the app'; start_macos ${ollama_flag[@]+"${ollama_flag[@]}"} --no-browser ;;
    3) say 'opening the app and its console in your browser'; start_macos ${ollama_flag[@]+"${ollama_flag[@]}"} ${trust_flag[@]+"${trust_flag[@]}"} ;;
    2)
      if [ -n "$(app_backends)" ]; then
        say 'the app already owns the home; opening its console in your browser'
        start_macos ${ollama_flag[@]+"${ollama_flag[@]}"} ${trust_flag[@]+"${trust_flag[@]}"}
      elif [ -n "$origin" ]; then
        # Setup used a server of yours that owns the home (open_server); open it, do not compete.
        say "your server already serves this home; opening $origin/"
        open "$origin/" 3>&- 4>&-
      else
        port=$(free_port 8790) || { warn 'no free loopback port in 8790-8889'; return 1; }
        say "serving the console from this terminal on port $port; press Ctrl-C to stop it"
        start_macos ${ollama_flag[@]+"${ollama_flag[@]}"} --standalone "$port"
      fi ;;
    *) warn "unknown choice: $c"; return 1 ;;
  esac
}

# --------------------------------------------------------------------- main
note "=== init.sh started $(date '+%Y-%m-%d %H:%M:%S %Z'); args: ${install_args[*]:-none}; choice ${choice:-ask}; interactive $interactive"
profile='' env_files='' home='' kc_service=''
step 'Check this Mac' required step_preflight
step 'Previous install (scripts/reset-macos.sh, --reset-home only)' optional step_previous_install
step 'Command Line Tools' required step_developer_tools
step 'Git hooks' optional step_checkout
step 'Install tools, backend and app (install-macos.sh)' required step_install
step 'Shell PATH for zsh or bash' optional step_shell_profile
step 'Admin password (replaced, kept in Keychain)' optional step_admin_password
step 'Web allowlist (web-allowlist-bootstrap.sh)' optional step_web_allowlist
step 'Automatic memory model (structured_memory.suggestion_supported)' optional step_auto_memory
step '/browse helper (browser/ Playwright, browser.sidecar)' optional step_browse_helper
close_server
summary
failed=0
for s in ${step_states[@]+"${step_states[@]}"}; do [ "$s" != FAILED ] || failed=1; done
launch || failed=1
[ "$failed" = 0 ] || exit 2
