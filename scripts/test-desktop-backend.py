#!/usr/bin/env python3
"""Public desktop sidecar tests. Disposable homes and a loopback model fixture; no external inference."""
import base64
import hashlib
import ssl
import contextlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import secrets
import select
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from unittest.mock import patch
import urllib.error
import urllib.request

# A cold macOS runner can spend seconds in first-process-launch before the
# binary's own main() runs, so these budget for the launch, not for the work.
STARTUP_TIMEOUT = 20
PORT_ATTEMPTS = 3


def free_port():
    """An ephemeral port the OS just handed out.

    Advisory only: the reservation must close before a child can bind the port,
    so anything else on the runner may take it in between. Callers that start a
    server retry on a fresh port rather than read one collision as a failure of
    the thing under test.
    """
    with contextlib.closing(socket.socket()) as reservation:
        reservation.bind(('127.0.0.1', 0))
        return reservation.getsockname()[1]


def await_headless(child, http, base):
    """The served page once the child answers, or None if it never does."""
    deadline = time.monotonic() + STARTUP_TIMEOUT
    while time.monotonic() < deadline:
        if child.poll() is not None:
            return None
        try:
            with http.open(base + '/', timeout=.2) as response:
                return response.read()
        except (urllib.error.URLError, TimeoutError):
            time.sleep(.02)
    return None


def fixture_passwords(home):
    """The fixture password, then a fresh home's one-time setup code. There is
    no shipped password to fall back to."""
    code = Path(home) / 'setup-code'
    return ('desktop-fixture-password',) + ((code.read_text().strip(),) if code.is_file() else ())


def serve_expecting_refusal(home):
    """Run `serve` on a fresh port until the port is actually ours.

    serve checks port_in_use *before* it reads .env and then exits 0 with an
    "already running" notice, so a lost port race looks like a refusal that
    never happened -- the caller's `assertNotEqual(returncode, 0)` fails and the
    credential path under test is never exercised.

    Exit 0 is precisely the collision signal here: a successful start would
    block until the timeout rather than return, and a genuine refusal is
    non-zero. Retrying it cannot mask a real failure, because the last result is
    returned either way and still gets asserted on.
    """
    for _ in range(PORT_ATTEMPTS):
        result = subprocess.run([str(BIN), 'serve', '--port', str(free_port())],
            env={'PATH': '/usr/bin:/bin', 'CGAGENTHARNESS_HOME': str(home)},
            cwd='/', capture_output=True, timeout=STARTUP_TIMEOUT)
        if result.returncode != 0:
            break
    return result


BIN = Path(os.environ.get("CGAH_TEST_BINARY", "target/release/cgagentharness")).resolve()
HTTP = urllib.request.build_opener(urllib.request.ProxyHandler({}))
SHIPPED_CONFIG = Path(__file__).resolve().parent.parent / 'assets/config.default.yaml'


def set_config(text, dotted, value):
    """Set the scalar at a dotted path whatever its shipped value, as tests/common's
    override_yaml does. Matching a literal default instead breaks on every default
    change (#685). Fails when the key is gone; drops that line's comment."""
    parts = dotted.split('.')
    lines = text.split('\n')
    parents = []
    for i, line in enumerate(lines):
        stripped = line.lstrip()
        if not stripped or stripped.startswith('#'):
            continue
        indent = len(line) - len(stripped)
        while parents and indent <= parents[-1]:
            parents.pop()
        key = stripped.split(':', 1)[0].strip()
        if len(parents) < len(parts) and key == parts[len(parents)] \
                and indent == (parents[-1] + 2 if parents else 0):
            if len(parents) == len(parts) - 1:
                lines[i] = f'{line[:indent]}{key}: {value}'
                return '\n'.join(lines)
            parents.append(indent)
    raise AssertionError(f'shipped config lost {dotted}')


def seed_home(home):
    """Seed a new home as ensure_layout does, with model startup probes off.

    The shipped config warms up and auto-tunes the configured Ollama model on
    every start (POST /api/generate), which loads a real model on a developer
    machine. ensure_layout seeds the empty web policy only when config.yaml is
    missing, so it is written here too; the binary's own fresh-home seeding is
    covered by tests/panels.rs web_tool_is_allowlist_only_ssrf_safe_and_bounded."""
    config = SHIPPED_CONFIG.read_text()
    for key in ('models.local_llm.warmup.enabled', 'models.local_llm.auto_tune'):
        config = set_config(config, key, 'false')
    (home / 'tools').mkdir(parents=True, exist_ok=True)
    (home / 'tools/web_allowlist.json').write_text(json.dumps({'version': 1, 'rules': []}))
    (home / 'config.yaml').touch(mode=0o600)
    (home / 'config.yaml').write_text(config)

class ModelFixture:
    """Exercise the real HTTP client without model downloads or cloud credentials."""
    def __init__(self, memory=False, replies=None):
        self.requests = []
        self.paths = []  # every (method, path), including the unrecorded 404s
        requests = self.requests
        paths = self.paths
        script = list(replies or [])

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass

            def do_GET(self):
                paths.append((self.command, self.path))
                if self.path != '/v1/models':
                    self.send_error(404)
                    return
                body = json.dumps({'data': [{'id': 'fixture-chat'}]}).encode()
                self.send_response(200)
                self.send_header('Content-Type', 'application/json')
                self.send_header('Content-Length', str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def do_POST(self):
                paths.append((self.command, self.path))
                if self.path == '/api/show':
                    # A local model: no remote_host, so the Ollama backend's
                    # remote-host check (ollama::refuse_unless_shown_local) passes.
                    self.rfile.read(int(self.headers.get('Content-Length') or 0))
                    body = json.dumps({'details': {'family': 'fixture'}}).encode()
                    self.send_response(200)
                    self.send_header('Content-Type', 'application/json')
                    self.send_header('Content-Length', str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                    return
                if self.path != '/v1/chat/completions':
                    self.send_error(404)
                    return
                request = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
                requests.append(request)
                content = script.pop(0) if len(script) > 1 else (script[0] if script else 'fixture reply')
                if memory and request.get('response_format') == {'type': 'json_object'}:
                    evidence = json.loads(request['messages'][-1]['content'])
                    # Distinct texts: the same text under two categories is one memory.
                    content = json.dumps({'candidates': [{
                        'action': 'add', 'category': category, 'content': text,
                        'sensitivity': 'normal', 'confidence': .9, 'source_refs': [evidence['episode_id']]
                    } for category, text in (
                        ('session_summary', 'The fixture user asked about units.'),
                        ('insight', 'The fixture user prefers metric units.'),
                    )]})
                body = json.dumps({
                    "model": request["model"],
                    "choices": [{"finish_reason": "stop", "message": {
                        "role": "assistant", "content": content}}],
                    "usage": {"prompt_tokens": 10, "completion_tokens": 2}
                }).encode()
                self.send_response(200)
                self.send_header('Content-Type', 'application/json')
                self.send_header('Content-Length', str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        self.server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        self.base = f'http://127.0.0.1:{self.server.server_port}/v1'
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def close(self):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=5)

class Sidecar:
    def __init__(self, home, key=None, protocol=2, extra_env=None):
        # Every name in src/server/env_keys.rs MANAGED_KEYS: an inherited value
        # wins over the fixture home's saved one.
        env = {k: v for k, v in os.environ.items() if k not in (
            "CGAGENTHARNESS_WEBHOOK_TOKEN", "SERPAPI_API_KEY", "GH_TOKEN",
            "TAVILY_API_KEY", "FIRECRAWL_API_KEY",
            "CGAGENTHARNESS_API_KEY", "GROK_API_KEY", "ANTHROPIC_API_KEY", "DEEPAGENT_API_KEY")}
        env["CGAGENTHARNESS_HOME"] = str(home)
        if extra_env:
            env.update(extra_env)
        self.home = Path(home)
        self.process = subprocess.Popen([str(BIN), "desktop"], stdin=subprocess.PIPE,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, cwd="/", env=env)
        self.challenge = secrets.token_hex(32)
        self.buffer = b""
        try:
            self.send({"protocol": protocol, "challenge": self.challenge, "initialize_key": key})
            self.hello = self.read()
        except BaseException:
            self.close()
            raise
        self.base = f'{self.hello.get("scheme", "https")}://127.0.0.1:{self.hello.get("port", 0)}'
        self.http = HTTP
        if self.hello.get('scheme') == 'https':
            der = base64.b64decode(self.hello['certificate_der'], validate=True)
            assert hashlib.sha256(der).hexdigest() == self.hello['certificate_sha256']
            context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
            context.load_verify_locations(cadata=ssl.DER_cert_to_PEM_cert(der))
            self.http = urllib.request.build_opener(urllib.request.ProxyHandler({}), urllib.request.HTTPSHandler(context=context))

    def send(self, frame):
        self.process.stdin.write(json.dumps(frame).encode() + b"\n")
        self.process.stdin.flush()

    def read(self):
        deadline = time.monotonic() + 25
        while b"\n" not in self.buffer:
            if time.monotonic() > deadline:
                raise AssertionError("private control deadline exceeded")
            ready, _, _ = select.select([self.process.stdout], [], [], .1)
            if ready:
                data = os.read(self.process.stdout.fileno(), 16384)
                if not data:
                    raise AssertionError("control channel closed before response")
                self.buffer += data
                assert len(self.buffer) <= 32768
        line, self.buffer = self.buffer.split(b"\n", 1)
        return json.loads(line)

    def request(self, path, headers=None, body=None, timeout=4):
        request = urllib.request.Request(self.base + path, headers=headers or {},
            data=None if body is None else json.dumps(body).encode())
        if body is not None:
            request.add_header("Content-Type", "application/json")
        try:
            response = self.http.open(request, timeout=timeout)
        except urllib.error.HTTPError as error:
            response = error
        with response:
            return response.status, response.read(), response.headers

    def authorize(self):
        """Disposable fixture account only; never read an operator credential."""
        html = self.request('/')[1]
        csrf = re.search(rb'<meta name="csrf-token" content="([^"]+)"', html).group(1).decode()
        headers = {'X-CyClaw-CSRF': csrf, 'Origin': self.base}
        for password in fixture_passwords(self.home):
            status, body, response_headers = self.request('/api/auth/login', headers, {'username':'admin','password':password})
            if status == 200:
                headers['Cookie'] = response_headers['Set-Cookie'].split(';')[0]
                if json.loads(body)['must_change_password']:
                    status, _, response_headers = self.request('/api/auth/password', headers, {'current_password':password,'password':'desktop-fixture-password'})
                    assert status == 200
                    headers['Cookie'] = response_headers['Set-Cookie'].split(';')[0]
                return headers
        raise AssertionError('fixture account login failed')

    def stderr_so_far(self):
        """Bytes already written to the child's stderr, without blocking on more."""
        stream = self.process.stderr
        if stream is None:
            return b""
        os.set_blocking(stream.fileno(), False)
        chunks = []
        try:
            while True:
                data = os.read(stream.fileno(), 65536)
                if not data:
                    break
                chunks.append(data)
        except BlockingIOError:
            pass
        finally:
            os.set_blocking(stream.fileno(), True)
        return b"".join(chunks)

    def close(self):
        if self.process.poll() is None:
            self.process.stdin.close()  # exercise parent EOF, not a global kill
            try:
                self.process.wait(timeout=15)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait()
                raise AssertionError("sidecar did not exit on parent EOF")
        for stream in (self.process.stdin, self.process.stdout, self.process.stderr):
            stream.close()

class DesktopPackaging(unittest.TestCase):
    def test_packager_uses_its_own_target_directories(self):
        with tempfile.TemporaryDirectory(prefix='cgah package fixture ') as temporary:
            root = Path(temporary)
            (root / 'scripts').mkdir()
            (root / 'desktop').mkdir()
            source = Path(__file__).resolve().parent / 'package-desktop.sh'
            script = root / 'scripts/package-desktop.sh'
            script.write_bytes(source.read_bytes())
            commands = root / 'bin'
            commands.mkdir()
            stubs = {
                'uname': '#!/bin/sh\ncase "$1" in -s) echo Darwin;; -m) echo arm64;; esac\n',
                'git': '#!/bin/sh\nexit 0\n',
                'codesign': '#!/bin/sh\nexit 0\n',
                'cargo': f'#!{sys.executable}\n' + '''import json, os
from pathlib import Path
root = Path(os.environ['PACKAGE_FIXTURE_ROOT'])
with (root / 'builds.jsonl').open('a') as out:
    out.write(json.dumps({'cwd': os.getcwd(), 'target': os.environ.get('CARGO_TARGET_DIR')}) + '\\n')
if Path.cwd().name == 'desktop':
    raise SystemExit(73)
binary = Path(os.environ['CARGO_TARGET_DIR']) / 'aarch64-apple-darwin/release/cgagentharness'
binary.parent.mkdir(parents=True, exist_ok=True)
binary.write_bytes(b'synthetic backend')
''',
            }
            for name, content in stubs.items():
                path = commands / name
                path.write_text(content)
                path.chmod(0o700)
            inherited = root / 'unrelated-target'
            result = subprocess.run(['bash', str(script)], cwd=root, capture_output=True,
                env={'PATH': f'{commands}{os.pathsep}{os.defpath}', 'CGAH_RELEASE_VERSION': '0.1.0',
                     'CARGO_TARGET_DIR': str(inherited), 'PACKAGE_FIXTURE_ROOT': str(root)})
            self.assertEqual(result.returncode, 73, 'fixture must reach the desktop build')
            builds = [json.loads(line) for line in (root / 'builds.jsonl').read_text().splitlines()]
            self.assertEqual([row['target'] for row in builds], [str(root / 'target'), str(root / 'desktop/target')])
            self.assertFalse(inherited.exists(), 'packaging must not modify the inherited target directory')


class DesktopBoundary(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory(prefix="cgah desktop fixture ")
        self.home = Path(self.directory.name) / "home"
        self.children = []

    def tearDown(self):
        for child in reversed(self.children):
            child.close()
        self.directory.cleanup()

    def start(self, **kwargs):
        if not (self.home / 'config.yaml').exists():
            seed_home(self.home)
        child = Sidecar(self.home, **kwargs)
        self.children.append(child)
        return child

    def test_web_provider_keys_in_the_parent_do_not_reach_the_fixture(self):
        with patch.dict(os.environ, {'TAVILY_API_KEY': 'fixture-tavily', 'FIRECRAWL_API_KEY': 'fixture-firecrawl'}):
            child = self.start()
            status, body, _ = child.request('/api/keys', child.authorize())
            self.assertEqual(status, 200)
            rows = {row['name']: row for row in json.loads(body)['keys']}
            for name in ('TAVILY_API_KEY', 'FIRECRAWL_API_KEY'):
                self.assertFalse(rows[name]['active_configured'], 'fixture must not inherit a provider credential')

    def enable_plaintext_key_file(self):
        """Fixture opt-in. The shipped default stays the OS credential store."""
        if not (self.home / 'config.yaml').is_file():
            self.start().close()
        config = self.home / 'config.yaml'
        config.write_text(set_config(config.read_text(), 'security.allow_plaintext_key_file', 'true'))

    def test_private_models_command_distinguishes_chat_and_planner_tags(self):
        self.start().close()
        fixture = ModelFixture()
        try:
            config = self.home / 'config.yaml'
            text = config.read_text()
            for section in ('models.local_llm', 'agentic.deepagent_github'):
                text = set_config(text, f'{section}.base_url', f'"{fixture.base}"')
                text = set_config(text, f'{section}.model', '"fixture-chat"')
            config.write_text(text)
            child = self.start()
            child.send({'command': 'models'})
            result = child.read()
            self.assertEqual(result['chat']['state'], 'installed')
            self.assertEqual(result['planner']['state'], 'installed')
            html = child.request('/')[1]
            csrf = re.search(rb'<meta name="csrf-token" content="([^"]+)"', html).group(1).decode()
            self.assertEqual(child.request('/api/model',
                child.authorize(), {'model': 'fixture-chat-mlx'})[0], 200)
            child.send({'command': 'models'})
            result = child.read()
            self.assertEqual(result['chat']['state'], 'tag_missing')
            self.assertEqual(result['planner']['state'], 'installed')
            self.assertEqual(fixture.requests, [], 'inventory must not request inference')
            self.assertNotIn(('POST', '/api/generate'), fixture.paths, 'inventory must not request inference')
        finally:
            fixture.close()

    @unittest.skipUnless(os.name == 'posix', 'private dotenv descriptor contract is Unix-only')
    def test_headless_loads_private_dotenv_with_explicit_environment_precedence(self):
        self.start().close()
        config = self.home / 'config.yaml'
        config.write_text(set_config(config.read_text(), 'security.allow_plaintext_key_file', 'true'))
        file_key = secrets.token_hex(32)
        override_key = secrets.token_hex(32)
        marker = self.home / 'must-not-be-created'
        dotenv = self.home / '.env'
        dotenv.write_text(f"export CGAGENTHARNESS_API_KEY='{file_key}'\n"
                          f"export GROK_API_KEY='$(touch {marker})'\n")
        dotenv.chmod(0o600)
        for override, file_present in ((None, True), (override_key, True), (override_key, False)):
            with self.subTest(explicit_environment=override is not None, file_present=file_present):
                if not file_present:
                    dotenv.unlink()
                # seed_home turned the shipped model startup probes off.
                env = {'PATH': '/usr/bin:/bin', 'CGAGENTHARNESS_HOME': str(self.home)}
                if override is not None:
                    env['CGAGENTHARNESS_API_KEY'] = override
                context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
                context.load_verify_locations(cafile=str(self.home / 'tls/server.pem'))
                http = urllib.request.build_opener(urllib.request.ProxyHandler({}), urllib.request.HTTPSHandler(context=context))
                with tempfile.TemporaryFile() as output:
                    # A lost race for the port is a runner collision, not a
                    # product failure. Retry on a fresh one, and if the child
                    # keeps dying, say why instead of 'headless startup exited'.
                    #
                    # Every attempt's output is kept. The credential-disclosure
                    # assertion in the finally below reads this same file, so
                    # truncating between attempts would discard a leak that
                    # happened on a failed startup and let the check pass on a
                    # later clean one. Each child inherits the fd and so appends
                    # from the offset the read below leaves at EOF.
                    for attempt in range(1, PORT_ATTEMPTS + 1):
                        port = free_port()
                        base = f'https://127.0.0.1:{port}'
                        child = subprocess.Popen([str(BIN), 'serve', '--port', str(port)],
                            env=env, cwd='/', stdout=output, stderr=output)
                        html = await_headless(child, http, base)
                        if html is not None:
                            break
                        child.kill()
                        child.wait(timeout=STARTUP_TIMEOUT)
                        output.seek(0)
                        self.assertLess(attempt, PORT_ATTEMPTS,
                            f'headless startup never answered on {PORT_ATTEMPTS} ports; '
                            f'child output across all attempts: {output.read()!r}')
                    try:
                        csrf = re.search(rb'<meta name="csrf-token" content="([^"]+)"', html).group(1).decode()
                        def request(path, headers, body=None):
                            req = urllib.request.Request(base + path, headers=headers, data=None if body is None else json.dumps(body).encode())
                            if body is not None: req.add_header('Content-Type','application/json')
                            try: response = http.open(req,timeout=5)
                            except urllib.error.HTTPError as error: response = error
                            with response: return response.status, response.read(), response.headers
                        headers={'X-CyClaw-CSRF':csrf,'Origin':base}
                        self.assertEqual(request('/api/keys',{**headers,'Authorization':'Bearer '+(override or file_key)})[0],401)
                        for password in fixture_passwords(self.home):
                            status,body,reply=request('/api/auth/login',headers,{'username':'admin','password':password})
                            if status==200: break
                        self.assertEqual(status,200)
                        headers['Cookie']=reply['Set-Cookie'].split(';')[0]
                        if json.loads(body)['must_change_password']:
                            status,_,reply=request('/api/auth/password',headers,{'current_password':password,'password':'desktop-fixture-password'})
                            self.assertEqual(status,200);headers['Cookie']=reply['Set-Cookie'].split(';')[0]
                        status,body,_=request('/api/keys',{**headers,'Authorization':'Bearer wrong-key'})
                        self.assertEqual(status,200)
                        keys=json.loads(body)['keys']
                        row=next(k for k in keys if k['name']=='CGAGENTHARNESS_API_KEY')
                        self.assertTrue(row['masked'].endswith((override or file_key)[-4:]))
                        self.assertFalse(marker.exists(), 'dotenv must never execute a shell')
                    finally:
                        child.terminate()
                        child.wait(timeout=5)
                        output.seek(0)
                        diagnostics = output.read()
                        self.assertNotIn(file_key.encode(), diagnostics)
                        self.assertNotIn(override_key.encode(), diagnostics)

    @unittest.skipUnless(sys.platform == 'linux', 'Linux without a session bus is the fail-closed store')
    def test_headless_leaves_legacy_dotenv_when_the_os_store_is_unavailable(self):
        self.start().close()
        config = self.home / 'config.yaml'
        self.assertIn('allow_plaintext_key_file: false', config.read_text())
        secret = secrets.token_hex(32)
        dotenv = self.home / '.env'
        dotenv.write_text(f"# keep\nexport CGAGENTHARNESS_API_KEY='{secret}'\n")
        dotenv.chmod(0o600)
        env = {'PATH': '/usr/bin:/bin', 'CGAGENTHARNESS_HOME': str(self.home)}
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        context.load_verify_locations(cafile=str(self.home / 'tls/server.pem'))
        http = urllib.request.build_opener(urllib.request.ProxyHandler({}), urllib.request.HTTPSHandler(context=context))
        with tempfile.TemporaryFile() as output:
            html = None
            child = None
            for attempt in range(1, PORT_ATTEMPTS + 1):
                port = free_port()
                base = f'https://127.0.0.1:{port}'
                child = subprocess.Popen([str(BIN), 'serve', '--port', str(port)],
                    env=env, cwd='/', stdout=output, stderr=output)
                html = await_headless(child, http, base)
                if html is not None:
                    break
                child.kill()
                child.wait(timeout=STARTUP_TIMEOUT)
            self.assertIsNotNone(html, 'headless startup never answered')
            try:
                csrf = re.search(rb'<meta name="csrf-token" content="([^"]+)"', html).group(1).decode()
                headers = {'X-CyClaw-CSRF': csrf, 'Origin': base}
                status, body, reply = None, None, None
                for password in fixture_passwords(self.home):
                    req = urllib.request.Request(base + '/api/auth/login', headers={**headers, 'Content-Type': 'application/json'},
                        data=json.dumps({'username': 'admin', 'password': password}).encode())
                    try:
                        response = http.open(req, timeout=5)
                    except urllib.error.HTTPError as error:
                        response = error
                    with response:
                        status, body, reply = response.status, response.read(), response.headers
                    if status == 200:
                        break
                self.assertEqual(status, 200)
                headers['Cookie'] = reply['Set-Cookie'].split(';')[0]
                if json.loads(body)['must_change_password']:
                    req = urllib.request.Request(base + '/api/auth/password', headers={**headers, 'Content-Type': 'application/json'},
                        data=json.dumps({'current_password': password, 'password': 'desktop-fixture-password'}).encode())
                    with http.open(req, timeout=5) as response:
                        self.assertEqual(response.status, 200)
                        headers['Cookie'] = response.headers['Set-Cookie'].split(';')[0]
                req = urllib.request.Request(base + '/api/keys', headers=headers)
                with http.open(req, timeout=5) as response:
                    payload = response.read()
                self.assertNotIn(secret.encode(), payload)
                parsed = json.loads(payload)
                row = next(item for item in parsed['keys'] if item['name'] == 'CGAGENTHARNESS_API_KEY')
                self.assertFalse(row['active_configured'])
                self.assertFalse(row['saved_configured'])
                warnings = ' '.join(parsed.get('credential_warnings') or [])
                self.assertIn('CGAGENTHARNESS_API_KEY', warnings)
                self.assertNotIn(secret, warnings)
                self.assertIn(secret, dotenv.read_text())
            finally:
                child.terminate()
                child.wait(timeout=5)
                output.seek(0)
                self.assertNotIn(secret.encode(), output.read())

    @unittest.skipUnless(os.name == 'posix', 'private dotenv descriptor contract is Unix-only')
    def test_headless_refuses_unsafe_dotenv_without_disclosing_credentials(self):
        self.start().close()
        dotenv = self.home / '.env'
        value = secrets.token_hex(32)
        safe_file = self.home / 'fixture-secret'
        safe_file.write_text(f"CGAGENTHARNESS_API_KEY='{value}'\n")
        safe_file.chmod(0o600)
        for case in ('public', 'symlink', 'directory', 'fifo', 'oversized', 'invalid', 'non-utf8'):
            with self.subTest(case=case):
                if case == 'symlink':
                    dotenv.symlink_to(safe_file)
                elif case == 'directory':
                    dotenv.mkdir()
                elif case == 'fifo':
                    os.mkfifo(dotenv, 0o600)
                else:
                    payload = safe_file.read_bytes()
                    if case == 'oversized':
                        payload += b'#' * 65537
                    elif case == 'invalid':
                        payload = b"CGAGENTHARNESS_API_KEY=''\n"
                    elif case == 'non-utf8':
                        payload += b'\xff'
                    dotenv.write_bytes(payload)
                    dotenv.chmod(0o644 if case == 'public' else 0o600)
                try:
                    result = serve_expecting_refusal(self.home)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn(b'credential file', result.stderr)
                    self.assertNotIn(value.encode(), result.stdout + result.stderr)
                finally:
                    if case == 'directory':
                        dotenv.rmdir()
                    else:
                        dotenv.unlink()

    def test_owned_readiness_is_not_operator_authorization(self):
        self.enable_plaintext_key_file()
        key = secrets.token_hex(32)
        seed = self.start(key=key)
        seed.close()
        config = self.home / 'config.yaml'
        config.write_text(set_config(config.read_text(), 'security.api_key_optional', 'false'))
        child = self.start()
        self.assertTrue(child.hello["api_key_optional"])
        self.assertEqual(child.hello["challenge"], child.challenge)
        self.assertEqual(child.hello["pid"], child.process.pid)
        self.assertEqual(child.request('/_desktop/ready')[0], 401)
        self.assertEqual(child.request('/_desktop/ready', {"x-cgah-readiness": "wrong"})[0], 401)
        self.assertEqual(child.request('/_desktop/ready', {"x-cgah-readiness": child.challenge})[0], 200)
        status, html, headers = child.request('/')
        self.assertEqual(status, 200)
        self.assertIn("default-src 'none'", headers["Content-Security-Policy"])
        self.assertNotIn(key.encode(), html)
        csrf = re.search(rb'<meta name="csrf-token" content="([^"]+)"', html).group(1).decode()
        self.assertEqual(child.request('/api/keys', {"Authorization": "Bearer " + child.challenge, "X-CyClaw-CSRF": csrf})[0], 401)
        auth = {**child.authorize(), "Authorization": "Bearer " + key}
        self.assertEqual(child.request('/api/keys', auth)[0], 200)
        self.assertEqual(child.request('/api/keys', {**auth, "Origin": "https://unapproved.invalid"})[0], 403)
        self.assertEqual(child.request('/api/keys', {**auth, "X-CyClaw-CSRF": "wrong"})[0], 403)
        child.send({"command": "approve"})
        self.assertEqual(child.read()["error"], "unknown_control_command")
        child.send({"command": "status"})
        self.assertEqual(child.read()["active"], 0)
        self.assertEqual((self.home / '.env').stat().st_mode & 0o777, 0o600)

    def test_fresh_home_requires_https_login_and_password_replacement(self):
        child = self.start()
        self.assertTrue(child.hello["api_key_optional"])
        self.assertFalse(child.hello["key_configured"])
        self.assertEqual(child.hello["scheme"],"https")
        with self.assertRaises(urllib.error.URLError): HTTP.open(child.base + "/api/status",timeout=2)
        html = child.request('/')[1]
        csrf = re.search(rb'<meta name="csrf-token" content="([^"]+)"', html).group(1).decode()
        headers = {"X-CyClaw-CSRF": csrf, "Origin": child.base}
        self.assertEqual(child.request('/api/keys', headers)[0], 401)
        headers = child.authorize()
        self.assertEqual(child.request('/api/keys', headers)[0], 200)
        status, body, _ = child.request('/api/web', headers)
        self.assertEqual(status, 200)
        self.assertTrue(json.loads(body)['enabled'])
        for path, request in [
            ('/api/web/fetch', {'url': 'https://example.com/'}),
            ('/api/web/search', {'query': 'fixture'}),
            ('/api/web/research', {'query': 'What does the fixture say?'}),
        ]:
            status, body, _ = child.request(path, headers, request)
            self.assertEqual(status, 409)
            self.assertEqual(json.loads(body)['detail']['code'], 'WEB_ALLOWLIST_EMPTY')
        self.assertEqual(child.request('/api/memory/add', headers, {"text":"authenticated fixture note"})[0], 200)
        self.assertEqual(child.request('/api/keys')[0], 401)
        self.assertEqual(child.request('/api/keys', {**headers, "Origin":"https://unapproved.invalid"})[0], 403)
        self.assertEqual(child.request('/api/keys', {**headers, "X-Forwarded-For":"127.0.0.1"})[0], 403)
        self.assertEqual(child.request('/api/agent/run', headers, {"instruction":"x", "branch":"codex/test", "commit_message":"test", "reason":"fixture"})[0], 409)

    def test_chat_goal_memory_and_model_survive_authenticated_backend_restart(self):
        model = ModelFixture()
        self.addCleanup(model.close)
        seed = self.start()
        seed.close()
        config = self.home / 'config.yaml'
        text = config.read_text()
        for section in ('models.local_llm', 'agentic.deepagent_github'):
            text = set_config(text, f'{section}.base_url', f'"{model.base}"')
        config.write_text(text)

        def headers_for(child):
            self.assertTrue(child.hello['api_key_optional'])
            self.assertFalse(child.hello['key_configured'])
            status, html, _ = child.request('/')
            self.assertEqual(status, 200)
            csrf = re.search(rb'<meta name="csrf-token" content="([^"]+)"', html).group(1).decode()
            return child.authorize()

        def call(child, headers, path, body=None, expected=200):
            status, payload, _ = child.request(path, headers, body)
            self.assertEqual(status, expected, payload)
            return json.loads(payload)

        child = self.start()
        headers = headers_for(child)
        session = call(child, headers, '/api/sessions', {"title": "restart fixture"}, expected=201)
        self.assertEqual(session['tokens']['total'], 0)
        sid = session['session_id']
        path = '/api/sessions/' + sid
        goal = 'Explain the repository checks'
        note = 'Prefer small patches'
        call(child, headers, path + '/goal', {"goal": goal})
        call(child, headers, '/api/memory/add', {"text": note})
        call(child, headers, '/api/memory', {"enabled": True})
        call(child, headers, '/api/model', {"model": "fixture-model"})
        reply = call(child, headers, '/api/chat', {"session_id": sid, "message": "first turn"})
        self.assertEqual(reply['reply'], 'fixture reply')
        self.assertEqual(reply['tally']['total'], 12)
        self.assertEqual(len(model.requests), 1)
        self.assertEqual(model.requests[0]['model'], 'fixture-model')
        self.assertIn(goal, model.requests[0]['messages'][0]['content'])
        self.assertIn(note, model.requests[0]['messages'][0]['content'])
        second = call(child, headers, '/api/sessions', {"title": "separate tally"}, expected=201)
        self.assertEqual(second['tokens']['total'], 0)
        second_path = '/api/sessions/' + second['session_id']
        other_reply = call(child, headers, '/api/chat', {"session_id": second['session_id'], "message": "other session"})
        self.assertEqual(other_reply['tally']['total'], 12)
        ledger = self.home / 'logs/spend.jsonl'
        ledger_before_restart = ledger.read_bytes()
        child.close()  # real parent EOF, then a fresh process against the same home

        restarted = self.start()
        fresh = headers_for(restarted)
        self.assertNotEqual(fresh['X-CyClaw-CSRF'], headers['X-CyClaw-CSRF'])
        stale = {**fresh, 'X-CyClaw-CSRF': headers['X-CyClaw-CSRF']}
        self.assertEqual(restarted.request(path, stale)[0], 403)
        restored = call(restarted, fresh, path)
        self.assertEqual(restored['title'], 'restart fixture')
        self.assertEqual(restored['goal'], goal)
        self.assertEqual(restored['tokens']['exchanges'], 1)
        self.assertEqual(restored['tokens']['total'], 12)
        self.assertEqual(call(restarted, fresh, second_path)['tokens']['total'], 12)
        self.assertEqual(ledger.read_bytes(), ledger_before_restart)
        self.assertEqual([m['content'] for m in restored['messages']], ['first turn', 'fixture reply'])
        self.assertTrue(call(restarted, fresh, '/api/memory')['enabled'])
        self.assertEqual(call(restarted, fresh, '/api/status')['model'], 'fixture-model')
        self.assertEqual(len(model.requests), 2, 'startup must not replay inference')
        self.assertNotIn(('POST', '/api/generate'), model.paths, 'startup must not request inference')
        reply = call(restarted, fresh, '/api/chat', {
            "session_id": sid, "message": "continue the goal", "loop": True})
        self.assertEqual(reply['tally']['exchanges'], 2)
        self.assertEqual(reply['tally']['total'], 24)
        self.assertEqual(len(model.requests), 3)
        request = model.requests[2]
        self.assertEqual(request['model'], 'fixture-model')
        self.assertIn(goal, request['messages'][0]['content'])
        self.assertIn(note, request['messages'][0]['content'])
        self.assertEqual([m['content'] for m in request['messages'][1:]],
            ['first turn', 'fixture reply', 'continue the goal'])
        self.assertEqual(call(restarted, fresh, path)['message_count'], 4)
        self.assertEqual(call(restarted, fresh, second_path)['tokens']['total'], 12)
        self.assertEqual(call(restarted, fresh, '/api/status')['total_tokens'], 36)
        newest = call(restarted, fresh, '/api/sessions', {}, expected=201)
        self.assertEqual(newest['tokens']['total'], 0)
        summary = call(restarted, fresh, '/api/spend/summary')
        self.assertEqual(summary['rows'], 3)
        self.assertEqual(summary['days'][0]['input_tokens'], 30)
        self.assertEqual(summary['days'][0]['output_tokens'], 6)
        self.assertTrue(ledger.read_bytes().startswith(ledger_before_restart))

    def test_goal_loop_and_web_allowlist_on_a_local_model(self):
        """A local fixture answers two loop turns and stops on GOAL_DONE.

        Web starts closed. An allowlisted public page is fetched. A host that
        was not allowed is refused before any dial.
        """
        model = ModelFixture(replies=["Still working on the goal.", "GOAL_DONE"])
        self.addCleanup(model.close)
        seed_home(self.home)
        config = self.home / 'config.yaml'
        config.write_text(set_config(config.read_text(), 'models.local_llm.base_url', f'"{model.base}"'))
        child = self.start()
        headers = child.authorize()

        def call(path, body=None, expected=200, timeout=4):
            status, payload, _ = child.request(path, headers, body, timeout=timeout)
            self.assertEqual(status, expected, payload)
            return json.loads(payload) if payload else {}

        denied = call('/api/web/fetch', {'url': 'https://example.com/'}, expected=409)
        self.assertEqual(denied['detail']['code'], 'WEB_ALLOWLIST_EMPTY')
        call('/api/web/allow', {'urls': ['https://example.com/*', 'https://www.example.com/*']})
        refused = call('/api/web/fetch', {'url': 'https://denied.example/secret'}, expected=400)
        self.assertEqual(refused['detail']['code'], 'WEB_HOST_DENIED')
        page = call('/api/web/fetch', {'url': 'https://example.com/'}, timeout=30)
        self.assertIn('Example Domain', page.get('title', '') + page.get('text', ''))
        self.assertEqual(page['status'], 200)

        call('/api/model', {'model': 'fixture-chat'})
        session = call('/api/sessions', {'title': 'loop fixture'}, expected=201)
        sid = session['session_id']
        goal = 'Stop when the fixture says the goal is done'
        started = call('/api/loop/start', {
            'session_id': sid, 'goal': goal, 'web_mode': 'off',
            'max_turns': 4, 'cooldown_ms': 0, 'max_failures': 1,
        })
        run_id = started['run']['run_id']
        deadline = time.monotonic() + 30
        run = started['run']
        while run['state'] == 'running' and time.monotonic() < deadline:
            time.sleep(0.05)
            run = call(f'/api/loop/status?run_id={run_id}')['run']
        self.assertEqual(run['state'], 'done', run)
        self.assertIn('GOAL_DONE', run['reason'])
        self.assertGreaterEqual(run['stats']['turns_completed'], 2)
        self.assertEqual(run['goal'], goal)
        stored = call('/api/sessions/' + sid)
        texts = [m['content'] for m in stored['messages']]
        self.assertIn('Still working on the goal.', texts)
        self.assertIn('GOAL_DONE', texts)
        self.assertGreaterEqual(len(model.requests), 2)
        self.assertTrue(all(item['model'] == 'fixture-chat' for item in model.requests))

    def test_a_cloud_model_answers_without_logging_the_key(self):
        """A test-support binary sends one cloud chat to a loopback fixture.

        Release and plain debug builds have no fixture switch, so runs against
        them skip this. ci.yml's browser-guards job (Linux) and macbook-e2e.yml
        set CGAH_E2E_CLOUD=1 and point at the test-support build.
        """
        if os.environ.get('CGAH_E2E_CLOUD') != '1':
            self.skipTest('cloud fixture runs only when CGAH_E2E_CLOUD=1')
        secret = 'cgah-test-synthetic-cloud-key'
        seen = []

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass

            def do_POST(self):
                seen.append((self.path, self.headers.get('Authorization', ''), self.rfile.read(int(self.headers.get('Content-Length') or 0))))
                body = json.dumps({
                    'status': 'completed',
                    'output': [{'type': 'message', 'content': [{'type': 'output_text', 'text': 'cloud fixture reply'}]}],
                    'usage': {'input_tokens': 4, 'output_tokens': 3},
                }).encode()
                self.send_response(200)
                self.send_header('Content-Type', 'application/json')
                self.send_header('Content-Length', str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        self.addCleanup(server.shutdown)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        origin = f'http://127.0.0.1:{server.server_port}/'
        seed_home(self.home)
        child = self.start(extra_env={
            'CGAH_TEST_CLOUD_BASE_URL': origin,
            'GROK_API_KEY': secret,
            'ANTHROPIC_API_KEY': secret,
        })
        headers = child.authorize()

        def call(path, body=None, expected=200):
            status, payload, _ = child.request(path, headers, body, timeout=20)
            self.assertEqual(status, expected, payload)
            return json.loads(payload)

        call('/api/model', {'model': 'grok', 'confirm': True})
        session = call('/api/sessions', {'title': 'cloud fixture'}, expected=201)
        reply = call('/api/chat', {'session_id': session['session_id'], 'message': 'cloud fixture prompt'})
        self.assertEqual(reply['reply'], 'cloud fixture reply')
        self.assertIn('grok', call('/api/status')['model'].lower())
        self.assertTrue(seen, 'the cloud fixture received no request')
        self.assertEqual(seen[0][0], '/responses')
        self.assertTrue(seen[0][1].startswith('Bearer '), 'cloud request was not authenticated')
        self.assertIn(b'cloud fixture prompt', seen[0][2])
        logs = child.stderr_so_far()
        log_dir = self.home / 'logs'
        if log_dir.is_dir():
            for path in log_dir.rglob('*'):
                if path.is_file():
                    logs += path.read_bytes()
        if secret.encode() in logs or secret.encode() in json.dumps(reply).encode():
            self.fail('the synthetic cloud key was written to a log or the chat reply')

    def test_completion_memory_uses_selected_model_and_requires_review(self):
        model = ModelFixture(memory=True)
        self.addCleanup(model.close)
        seed_home(self.home)
        config = self.home / 'config.yaml'
        text = set_config(config.read_text(), 'models.local_llm.base_url', f'"{model.base}"')
        text = set_config(text, 'structured_memory.suggestion_idle_ms', '10')
        config.write_text(set_config(text, 'structured_memory.suggestion_supported',
            '[{ model: "fixture-memory-local", modes: [summaries, insights, both] }]'))
        child = self.start()
        headers = child.authorize()

        def call(path, body=None, expected=200):
            status, payload, _ = child.request(path, headers, body)
            self.assertEqual(status, expected, payload)
            return json.loads(payload)

        # D7: an unlisted local model completes the chat but never runs inference.
        call('/api/model', {'model': 'fixture-unlisted-local'})
        refused = call('/api/chat', {'message': 'I always prefer imperial units.'})
        self.assertIs(refused['memory_suggestion']['queued'], False, refused)
        self.assertEqual(refused['memory_suggestion']['reason'], 'unsupported_model_mode', refused)
        selected = 'fixture-memory-local'
        call('/api/model', {'model': selected})
        chat = call('/api/chat', {'message': 'I always prefer metric units.'})
        self.assertTrue(chat['memory_suggestion']['queued'], chat)
        deadline = time.monotonic() + 10
        while True:
            proposals = call('/api/structured-memory/proposals?status=pending')['proposals']
            if len(proposals) == 2 or time.monotonic() >= deadline:
                break
            time.sleep(.05)
        self.assertEqual(len(proposals), 2)
        self.assertEqual(call('/api/structured-memory/facts')['facts'], [])
        inference = [r for r in model.requests if r.get('response_format') == {'type': 'json_object'}]
        self.assertEqual(len(inference), 1)
        self.assertEqual(inference[0]['model'], selected)
        self.assertEqual(inference[0]['max_tokens'], 1024)
        self.assertNotIn('tools', inference[0])
        self.assertEqual({p['source_episode_ids'][0] for p in proposals}, {chat['episode']['id']})
        run = call('/api/structured-memory/consolidation')['runs'][0]
        self.assertEqual((run['state'], run['model_id'], run['proposal_count']), ('done', selected, 2))
        proposal = proposals[0]
        path = '/api/structured-memory/proposals/' + proposal['id']
        decision = {'revision': proposal['revision'], 'apply': True, 'reason': 'Reviewed synthetic preference'}
        call(path, decision, expected=400)
        call(path, {**decision, 'confirm': True, 'reason': ' '}, expected=400)
        call(path, {**decision, 'confirm': True, 'revision': '0' * 64}, expected=409)
        self.assertEqual(call('/api/structured-memory/facts')['facts'], [])
        call(path, {**decision, 'confirm': True})
        self.assertEqual(len(call('/api/structured-memory/facts')['facts']), 1)
        rejected = proposals[1]
        call('/api/structured-memory/proposals/' + rejected['id'], {
            'revision': rejected['revision'], 'apply': False, 'confirm': True, 'reason': 'Summary not needed'
        })
        self.assertEqual(call('/api/structured-memory/proposals?status=pending')['proposals'], [])
        child.close()
        child = self.start()
        headers = child.authorize()
        self.assertEqual(len(call('/api/structured-memory/facts')['facts']), 1)
        self.assertEqual(call('/api/structured-memory/proposals?status=pending')['proposals'], [])

    def test_home_lock_prevents_second_writer_and_releases_after_eof(self):
        first = self.start()
        second = self.start()
        self.assertEqual(second.hello["error"], "home_unavailable")
        first.close()
        third = self.start()
        self.assertIn("port", third.hello)

    def test_unrelated_listener_is_never_adopted(self):
        with contextlib.closing(socket.socket()) as listener:
            listener.bind(('127.0.0.1', 0))
            listener.listen()
            port = listener.getsockname()[1]
            self.home.mkdir()
            (self.home / 'harness.json').write_text(json.dumps({"port": port}))
            child = self.start()
            self.assertNotEqual(port, child.hello["port"])
            child.close()
            self.assertEqual(listener.getsockname()[1], port)

    def test_private_dotenv_is_data_and_existing_values_are_preserved(self):
        self.enable_plaintext_key_file()
        marker = Path(self.directory.name) / 'must-not-exist'
        key = f'$(touch {marker})'
        env_file = self.home / '.env'
        original = f"# unrelated comment\nUNRELATED=value\nexport CGAGENTHARNESS_API_KEY='{key}'\n"
        env_file.write_text(original)
        env_file.chmod(0o600)
        child = self.start()
        self.assertTrue(child.hello['key_configured'])
        self.assertFalse(marker.exists())
        child.close()
        refused = self.start(key='replacement')
        self.assertEqual(refused.hello['error'], 'key_exists')
        self.assertEqual(env_file.read_text(), original)

    def test_unsafe_credentials_and_protocol_fail_closed(self):
        self.home.mkdir()
        env_file = self.home / '.env'
        env_file.write_text('CGAGENTHARNESS_API_KEY=private-fixture\n')
        env_file.chmod(0o644)
        child = self.start()
        self.assertEqual(child.hello['error'], 'credentials_unreadable')
        child.close()
        wrong = self.start(protocol=999)
        self.assertEqual(wrong.hello['error'], 'startup_failed')

    def test_invalid_settings_startup_names_only_the_recovery_field(self):
        # Use the real child and fresh-home seeding, with no model fixture.
        # Settings validation fails before startup probes or a listener start.
        for field in ('soul_enabled', 'memory_enabled', 'port',
                      'selected_model', 'selected_model_config'):
            with self.subTest(field=field):
                home = Path(self.directory.name) / field
                home.mkdir(mode=0o700)
                settings = home / 'harness.json'
                marker = 'private-settings-value-' + secrets.token_hex(16)
                original = json.dumps({field: {'private': marker}})
                settings.write_text(original)
                result = subprocess.run([str(BIN), 'desktop'], cwd='/',
                    env={'PATH': '/usr/bin:/bin', 'CGAGENTHARNESS_HOME': str(home)},
                    input=json.dumps({'protocol': 2, 'challenge': 'a' * 64}) + '\n',
                    capture_output=True, text=True, timeout=STARTUP_TIMEOUT)
                self.assertEqual(result.returncode, 3)
                self.assertEqual(settings.read_text(), original)
                output = result.stdout + result.stderr
                self.assertFalse(marker in output, 'startup must not disclose settings values')
                self.assertFalse(str(home) in output, 'startup must not disclose home paths')
                self.assertEqual([json.loads(line) for line in result.stdout.splitlines()], [{
                    'error': 'startup_failed',
                    'message': f'Backend startup failed. Fix or delete the {field} field in '
                               'harness.json (a missing field uses its default), then retry.',
                }])

    def test_retained_runs_reconcile_only_after_worker_lease_releases(self):
        self.enable_plaintext_key_file()
        key = secrets.token_hex(24)
        child = self.start(key=key)
        child.close()
        config = self.home / 'config.yaml'
        text = set_config(config.read_text(), 'agentic.enabled', 'true')
        config.write_text(set_config(text, 'agentic.repo', '"fixture/repository"'))
        runs = self.home / 'data/agentic/workspaces/runs'
        runs.mkdir(parents=True, exist_ok=True)
        run_id = 'a' * 32
        (runs / (run_id + '.json')).write_text(json.dumps({'run_id':run_id,'repo':'fixture','dest':str(self.home / 'missing-clone'),'status':'running'}))
        lease = subprocess.Popen(['python3','-c', 'import fcntl,sys; f=open(sys.argv[1],"w"); fcntl.flock(f,fcntl.LOCK_EX); print("ready",flush=True); sys.stdin.read()', str(runs / (run_id + '.lease'))], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        try:
            self.assertEqual(lease.stdout.readline(), b'ready\n')
            child = self.start()
            html = child.request('/')[1]
            csrf = re.search(rb'<meta name="csrf-token" content="([^"]+)"', html).group(1).decode()
            auth = {**child.authorize(),"Authorization":"Bearer " + key}
            self.assertEqual(child.request('/api/agent/runs')[0], 401)  # account required before CSRF
            def listing():
                status, body, _ = child.request('/api/agent/runs', auth)
                self.assertEqual(status, 200)
                return json.loads(body)['parsed']['runs'][0]['status']
            self.assertEqual(listing(), 'running')
            # Closing the test worker's parent channel ends real OS ownership.
            lease.stdin.close(); lease.wait(timeout=3)
            self.assertEqual(listing(), 'interrupted')
            self.assertEqual(json.loads((runs / (run_id + '.json')).read_text())['status'], 'interrupted')
        finally:
            if lease.poll() is None: lease.kill(); lease.wait()
            lease.stdout.close()
            if not lease.stdin.closed: lease.stdin.close()

if __name__ == '__main__':
    unittest.main(verbosity=2)
