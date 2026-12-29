#!/usr/bin/env python3
"""Offline witnesses for fs.read and fs.write through the dekopon-brokerd of the pinned SDK release.

Runs the built component in a real broker with a real workspace pool and checks, from the agent's
side of the socket: a put read back in a fresh invocation and after a broker restart; 40 overwrites
that each land or keep the old bytes; a file past one 256 KiB host read round-tripping byte for
byte; a quota refusal at a lowered storage.fs.perPool.maxBytes while reads keep answering; two
conversations that don't see each other's files; ls, stat, du and df answering without the fs prefix
as they do with it; fs edit changing one file, several, none when one of them can't be changed, and
one near the 16 MiB limits; fs diff of two files and of piped text; fs rm -r freeing a large tree's
bytes and file slots; and a grant of fs.read alone refusing every write command.

The 0.128.0 broker sometimes hands piped stdin to the guest as an immediate end of input. fs put
refuses an empty read, so that loss is an error the agent sees and never an emptied file. Each
overwrite below is checked to either land or keep the old bytes, never to empty the file; a put
refused for empty stdin is sent again, as an agent would, and the retries are counted and printed.
Stdin is written as soon as the request is sent, with no delay.
"""
import array
import json
import os
import pathlib
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time

ROOT = pathlib.Path(__file__).resolve().parent.parent
BROKER = os.environ.get("DEKOPON_BROKERD", "dekopon-brokerd")
COMPONENT = pathlib.Path(os.environ.get("DEKOPON_PROVIDER_COMPONENT", ROOT / "fs-provider.wasm"))
VERSION = "dekopon-brokerd 0.128.0"
SUBJECT = "drn:slack:user:t0123abc:u9xyz"
TRACE_PARENT = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"
API = "dekopon.dev/broker/v1alpha2"
KIB = 1024
MIB = 1024 * KIB
LIMITS = {
    "maxRootBytes": 2048 * MIB,
    "maxNamespaces": 4096,
    "maxNamespaceBytes": 64 * MIB,
    "maxFilesPerNamespace": 64,
    "maxFileBytes": 16 * MIB,
    "maxOpenHandles": 256,
    "maxHandlesPerInvocation": 32,
    "maxHostCallsPerInvocation": 4096,
    "maxReadBytesPerCall": 256 * KIB,
    "maxReadBytesPerInvocation": 16 * MIB,
    "maxWriteBytesPerCall": 16 * MIB,
    "maxWriteBytesPerInvocation": 16 * MIB,
    "maxEntropyBytesPerCall": 256,
    "maxEntropyBytesPerInvocation": 4096,
    "lockTimeoutMs": 5000,
    "finalizationBudgetMs": 5000,
    "maxActiveInvocations": 64,
    "startupMaxEntries": 100000,
}
READ = {"constraints": {"storage": {
    "interface": "workspace", "access": "read-only", "scope": "shared-conversation",
}}}
WRITE = {"constraints": {"storage": {
    "interface": "workspace", "access": "read-write", "scope": "shared-conversation",
}}}
BOTH = {"fs.read": READ, "fs.write": WRITE}
# The free-disk floor is lowered so a full laptop disk can't be the limit that answers.
ROOMY = {"minFreeDiskBytes": MIB}


def private(path, mode=0o600):
    os.chmod(path, mode)


def read_frame(connection):
    def exactly(count):
        data = bytearray()
        while len(data) < count:
            chunk = connection.recv(count - len(data))
            if not chunk:
                raise AssertionError("broker closed the connection mid-frame")
            data.extend(chunk)
        return bytes(data)

    (length,) = struct.unpack(">I", exactly(4))
    return json.loads(exactly(length))


def write_frame(connection, body, descriptors=()):
    frame = json.dumps(body).encode()
    payload = [struct.pack(">I", len(frame)) + frame]
    if descriptors:
        connection.sendmsg(payload, [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array.array("i", descriptors))])
    else:
        connection.sendall(payload[0])


class Broker:
    def __init__(self, home, grants=BOTH, fs=None):
        self.home = home
        self.socket = home / "broker.sock"
        self.log = home / "broker.log"
        self.sequence = 0
        config = {
            "apiVersion": "dekopon.dev/brokerd/v1alpha1",
            "socketPath": str(self.socket),
            "policiesPath": "policies.cedar",
            "providers": ["fs-provider.wasm"],
            "strict": True,
            "identities": [{
                "uid": os.getuid(),
                "principal": "gateway",
                "actor": {"type": "service", "principal": "gateway"},
                "attestor": {"namespaces": ["drn:slack:*:t0123abc:*"]},
            }],
            "principals": {"tester": {"subjects": [SUBJECT]}},
            "capabilities": {"fs": {"constraints": {"timeoutMs": 30000}, "capabilities": grants}},
            "storage": {"rootPath": "storage", **LIMITS, "fs": {**ROOMY, **(fs or {})}},
        }
        (home / "broker.yaml").write_text(json.dumps(config))
        private(home / "broker.yaml")
        log = open(self.log, "ab")
        self.process = subprocess.Popen(
            [BROKER, "--config", str(home / "broker.yaml")],
            stdout=log, stderr=subprocess.STDOUT, env={**os.environ, "RUST_LOG": "info"},
        )
        log.close()
        deadline = time.monotonic() + 60
        while not self.socket.exists():
            if self.process.poll() is not None or time.monotonic() > deadline:
                self.stop()
                raise AssertionError(f"brokerd did not start: {self.log.read_text()[-2000:]}")
            time.sleep(0.01)

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.stop()

    def stop(self):
        if self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(timeout=20)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait(timeout=5)
        if self.socket.exists():
            self.socket.unlink()

    def run(self, argv, stdin=None, conversation="c0123abc", word="fs"):
        """Runs `word argv` as one agent invocation."""
        self.sequence += 1
        invocation = f"fs-verify-{os.getpid()}-{self.sequence}"
        request = {
            "operation": "run",
            "attestation": {
                "subjects": [SUBJECT],
                "agent": "reviewer",
                "invocation": invocation,
                "scope": {
                    "transport": "scientist-slack",
                    "kind": "slack",
                    "trigger": "message",
                    "conversation": {
                        "kind": "channel", "container": "t0123abc", "id": conversation,
                        "thread": "1712345678.000100",
                    },
                    "level": "channel",
                },
            },
            "traceParent": TRACE_PARENT,
            "invocation": invocation,
            "word": word,
            "argv": [{"text": word} for word in argv],
            "assets": [],
            "sendsRemaining": 0,
            "streams": {"stdin": stdin is not None},
        }
        out_read, out_write = socket.socketpair()
        passed = [out_write]
        feeder = None
        if stdin is not None:
            in_read, in_write = socket.socketpair()
            passed.insert(0, in_read)

            def feed():
                try:
                    in_write.sendall(stdin)
                finally:
                    in_write.close()

            feeder = threading.Thread(target=feed)
        captured = bytearray()

        def drain():
            while chunk := out_read.recv(65536):
                captured.extend(chunk)

        reader = threading.Thread(target=drain)
        reader.start()
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as connection:
            connection.connect(str(self.socket))
            write_frame(connection, {"apiVersion": API, "request": request},
                        [end.fileno() for end in passed])
            for end in passed:
                end.close()
            if feeder:
                feeder.start()
            response = read_frame(connection)
        if feeder:
            feeder.join(timeout=60)
        reader.join(timeout=60)
        out_read.close()
        return bytes(captured), response


def outcome_of(response):
    return response["response"]["outcome"]


def invoked(response, capability):
    outcome = outcome_of(response)
    assert outcome["type"] == "invoked", response
    assert outcome["capability"] == capability, response
    return outcome["result"]


def status_of(result):
    return 0 if result["outcome"] == "Succeeded" else result.get("exitStatus")


def message_of(result):
    return result.get("detail", {}).get("message", "")


def capability_of(argv):
    return "fs.write" if argv[0] in ("put", "edit", "mkdir", "rm", "mv") else "fs.read"


def ok(broker, argv, stdin=None, **kwargs):
    stdout, response = broker.run(argv, stdin, **kwargs)
    result = invoked(response, capability_of(argv))
    assert status_of(result) == 0, (argv, response)
    return stdout


def same(got, want):
    assert got == want, f"got {len(got)} bytes {got[:120]!r}, wanted {len(want)} bytes {want[:120]!r}"


EMPTY = "stdin was empty, so nothing was written"
RETRIES = {"count": 0}


def put(broker, path, data, attempts=20, **kwargs):
    """`fs put path`, sent again while the broker loses stdin and fs put refuses the empty read."""
    for _ in range(attempts):
        stdout, response = broker.run(["put", path], data, **kwargs)
        result = invoked(response, "fs.write")
        if status_of(result) == 0:
            same(stdout, b"")
            return
        assert EMPTY in message_of(result), (path, response)
        RETRIES["count"] += 1
    raise AssertionError(f"fs put {path}: stdin lost {attempts} times in a row")


def overwrites(broker, path, rounds):
    """Overwrites `path` `rounds` times. Each lands, or is refused for lost stdin and keeps the old
    bytes; none leaves the file empty. Returns how many landed and how many were refused."""
    landed = lost = 0
    current = ok(broker, ["cat", path])
    assert current, path
    for round_ in range(rounds):
        new = f"round {round_} of {path}\n".encode()
        _, response = broker.run(["put", path], new)
        result = invoked(response, "fs.write")
        if status_of(result) == 0:
            landed += 1
            current = new
        else:
            assert EMPTY in message_of(result), response
            lost += 1
        same(ok(broker, ["cat", path]), current)
    return landed, lost


def refused(broker, argv, stdin=None, **kwargs):
    stdout, response = broker.run(argv, stdin, **kwargs)
    result = invoked(response, capability_of(argv))
    assert status_of(result) not in (0, None), (argv, response)
    return stdout, result


def same_without_prefix(broker, argv):
    """`argv` typed without the fs prefix answers as `fs argv` does, through fs.read."""
    short = broker.run(argv[1:], word=argv[0])
    full = broker.run(argv)
    answers = []
    for stdout, response in (short, full):
        outcome = outcome_of(response)
        if outcome["type"] == "invoked":
            result = invoked(response, "fs.read")
            answers.append((stdout, result["outcome"], status_of(result), message_of(result)))
        else:
            assert outcome["type"] in ("rendered", "refused"), response
            answers.append((stdout, outcome))
    assert answers[0] == answers[1], (argv, answers)
    return answers[0]


def edits(broker):
    """`fs edit` through the broker: one file, two, none, a file named twice, and one near 16 MiB."""
    put(broker, "a.rs", b"#![forbid(unsafe_code)]\r\n")
    put(broker, "b.rs", b"\n#![forbid(unsafe_code)]")
    change = ["--old", "forbid(unsafe_code)", "--new", "deny(unsafe_code)"]
    # The second: the provider ends well, and the broker refuses its commits, as it does when another
    # writer was there.
    for paths, said in ((["a.rs", "report.md", "b.rs"], "fs edit: 'report.md': --old was not found; nothing was written"),
                        (["b.rs", "a.rs", "a.rs"], "/a.rs")):
        _, response = broker.run(["edit", *paths, *change])
        result = invoked(response, "fs.write")
        assert result["outcome"] == "Failed" and message_of(result).strip() == said, response
        assert (said == "/a.rs") == (result["detail"]["code"] == "changed"), response
        print(f"edit {' '.join(paths)}: {result['detail']['code']}: {said}")
        same(ok(broker, ["cat", "a.rs"]), b"#![forbid(unsafe_code)]\r\n")
        same(ok(broker, ["cat", "b.rs"]), b"\n#![forbid(unsafe_code)]")
    same(ok(broker, ["edit", "a.rs", "b.rs", *change]),
         b"a.rs: replaced 1, at line 1\nb.rs: replaced 1, at line 2\n")
    same(ok(broker, ["cat", "a.rs"]), b"#![deny(unsafe_code)]\r\n")
    same(ok(broker, ["cat", "b.rs"]), b"\n#![deny(unsafe_code)]")
    # The guest holds the file and its new text at once, inside the broker's default guest memory.
    large = b"ab" * (8 * MIB - 32)
    put(broker, "large.txt", large)
    said = ok(broker, ["edit", "large.txt", "--all", "--old", "b", "--new", "c"])
    same(said, f"large.txt: replaced {len(large) // 2}, at line 1\n".encode())
    same(ok(broker, ["cat", "large.txt"]), large.replace(b"b", b"c"))
    for path in ("a.rs", "b.rs", "large.txt"):
        ok(broker, ["rm", path])
    print(f"edits land whole, and one of {len(large)} bytes with {len(large) // 2} places fits")


def diffs(broker):
    """`fs diff` through the broker: two files, piped text, equal files, trouble, and large files."""
    old, new = b"one\ntwo\nthree\n", b"one\n2\nthree\n"
    hunk = b"--- a/old.txt\n+++ b/old.txt\n@@ -1,3 +1,3 @@\n one\n-two\n+2\n three\n"
    put(broker, "old.txt", old)
    put(broker, "new.txt", new)

    def diff(against, stdin=None):
        stdout, response = broker.run(["diff", "old.txt", against], stdin)
        result = invoked(response, "fs.read")
        return stdout, status_of(result), message_of(result).strip()

    said = diff("new.txt")
    assert said == (hunk, 1, "fs diff: 'old.txt' and 'new.txt' differ"), said
    # Lost stdin reads as empty text, which removes every line.
    for _ in range(20):
        said = diff("-", new)
        if b"+0,0" not in said[0]:
            break
        RETRIES["count"] += 1
    assert said == (hunk, 1, "fs diff: 'old.txt' and stdin differ"), said
    said = diff("old.txt")
    assert said == (b"", 0, ""), said
    stdout, status, said = diff("nope.txt")
    assert (stdout, status) == (b"", 2) and "'nope.txt': not-found" in said, said
    print("diff: a file and piped text differ (1), equal files print nothing (0), a missing file (2)")
    # One line in a hundred differs.
    lines = [b"%063d\n" % line for line in range(6 * MIB // 64)]
    put(broker, "old.txt", b"".join(lines))
    lines[::100] = [b"x" + line[1:] for line in lines[::100]]
    put(broker, "new.txt", b"".join(lines))
    stdout, status, said = diff("new.txt")
    changed = len(lines[::100])
    assert status == 1 and stdout.count(b"\n+x") == changed, (status, said, len(stdout))
    print(f"  two files of {6 * MIB} bytes with {changed} changed lines fit the default limits")
    for path in ("old.txt", "new.txt"):
        ok(broker, ["rm", path])


def seed_tree(home):
    """Populate the temporary pool while the broker is stopped. Startup recounts its usage."""
    repo, = (home / "storage").rglob("repo")
    for index in range(2500):
        directory = repo / f"d{index}"
        directory.mkdir(mode=0o700)
        for number in range(index, 14000, 2500):
            (directory / f"f{number}").write_bytes(b"x")


def remove_tree(broker, before):
    same(ok(broker, ["du", "repo"]), b"path: repo\nbytes: 14000\nfiles: 14000\ndirectories: 2500\n")
    full = ok(broker, ["df"]).splitlines()
    assert full[0] != before[0] and full[2] != before[2], full
    start = time.monotonic()
    same(ok(broker, ["rm", "-r", "repo"]), b"")
    elapsed = time.monotonic() - start
    after = ok(broker, ["df"]).splitlines()
    assert after[:3] == before[:3], (before, full, after)
    _, result = refused(broker, ["stat", "repo"])
    assert "not-found" in message_of(result), result
    print(f"rm -r: 14000 files in 2500 directories in {elapsed:.3f}s, df back to {after[0].decode()}, {after[2].decode()}")


def home_dir():
    temporary = tempfile.TemporaryDirectory(prefix="fs-broker-")
    home = pathlib.Path(temporary.name).resolve()
    private(home, 0o700)
    shutil.copyfile(COMPONENT, home / "fs-provider.wasm")
    private(home / "fs-provider.wasm")
    (home / "policies.cedar").write_text('@id("fs") permit(principal, action, resource);\n')
    private(home / "policies.cedar")
    return temporary, home


def main():
    version = subprocess.run([BROKER, "--version"], capture_output=True, text=True, timeout=25)
    assert version.stdout.strip() == VERSION, version.stdout
    print(version.stdout.strip())
    temporary, home = home_dir()
    try:
        report = "# Report\n\nline two\n".encode()
        big = os.urandom(MIB + 64 * KIB + 123)
        with Broker(home) as broker:
            put(broker, "report.md", report)
            same(ok(broker, ["cat", "report.md"]), report)
            same(ok(broker, ["cat", "report.md", "--lines", "3:3"]), b"line two\n")
            print("put, then cat in a fresh invocation: same bytes")

            put(broker, "big.bin", big)
            same(ok(broker, ["cat", "big.bin"]), big)
            same(ok(broker, ["cat", "big.bin", "--offset", str(300 * KIB), "--limit", str(70 * KIB)]),
                 big[300 * KIB:370 * KIB])
            stat = ok(broker, ["stat", "big.bin"]).decode()
            assert f"size: {len(big)}\n" in stat, stat
            print(f"a {len(big)}-byte file (past 64 KiB and one 256 KiB host read) round-trips byte for byte")

            landed, lost = overwrites(broker, "report.md", 40)
            print("40 overwrites, stdin written at once: "
                  f"{landed} landed, {lost} refused for lost stdin and kept the old file, none emptied it")
            put(broker, "report.md", b"final\n")

            ok(broker, ["mkdir", "-p", "scripts/lib"])
            put(broker, "scripts/stats.py", b"print(sum(range(10)))\n")
            listing = ok(broker, ["ls", "-l", "scripts"]).decode()
            assert listing.startswith("d            0 ") and listing.rstrip().endswith("stats.py"), listing
            _, result = refused(broker, ["rm", "scripts"])
            assert "not-empty" in message_of(result) and "'scripts'" in message_of(result), result
            ok(broker, ["mv", "scripts/stats.py", "scripts/lib"])
            print(ok(broker, ["du", "scripts"]).decode().strip().replace("\n", ", "))
            print(ok(broker, ["df"]).decode().rstrip().replace("\n", "\n  "))

            for argv in (["ls"], ["ls", "-l"], ["ls", "-l", "scripts"], ["stat", "report.md"], ["du"],
                         ["du", "scripts"], ["df"]):
                stdout, _, status, _ = same_without_prefix(broker, argv)
                assert status == 0 and stdout, (argv, stdout)
            _, _, status, message = same_without_prefix(broker, ["stat", "nope"])
            assert status == 1 and "fs stat: 'nope': not-found" in message, message
            for argv in (["ls", "--help"], ["stat"], ["ls", ".."]):
                same_without_prefix(broker, argv)
            print("ls, stat, du and df answer without the fs prefix as with it, refusals and help included")
            print("  " + ok(broker, ["ls", "-l"]).decode().rstrip().replace("\n", "\n  "))
            edits(broker)
            diffs(broker)
            before = ok(broker, ["df"]).splitlines()
            ok(broker, ["mkdir", "repo"])

        seed_tree(home)
        with Broker(home) as broker:
            remove_tree(broker, before)
            same(ok(broker, ["cat", "report.md"]), b"final\n")
            same(ok(broker, ["cat", "big.bin"]), big)
            same(ok(broker, ["cat", "scripts/lib/stats.py"]), b"print(sum(range(10)))\n")
            print("after a broker restart the files are all there")

            same(ok(broker, ["ls"], conversation="c0456def"), b"")
            _, result = refused(broker, ["cat", "report.md"], conversation="c0456def")
            assert "not-found" in message_of(result), result
            put(broker, "report.md", b"other conversation\n", conversation="c0456def")
            same(ok(broker, ["cat", "report.md"]), b"final\n")
            same(ok(broker, ["cat", "report.md"], conversation="c0456def"), b"other conversation\n")
            print("a second conversation sees none of the first one's files, and they keep their own")

        cap = 2 * MIB
        with Broker(home, fs={"perPool": {"maxBytes": cap, "maxFileBytes": cap}}) as broker:
            more = os.urandom(MIB)
            for _ in range(20):
                _, result = refused(broker, ["put", "more.bin"], stdin=more)
                message = message_of(result).strip()
                if EMPTY not in message:
                    break
                RETRIES["count"] += 1
            print(f"quota: exit {status_of(result)}: {message}")
            assert "pool-bytes" in message and "'more.bin'" in message and f"cap {cap}" in message, result
            same(ok(broker, ["cat", "report.md"]), b"final\n")
            same(ok(broker, ["cat", "big.bin"]), big)
            put(broker, "small.txt", b"fits\n")
            same(ok(broker, ["cat", "small.txt"]), b"fits\n")
            print("  reads still answer, and a write that fits still lands")
            print("  " + ok(broker, ["df"]).decode().rstrip().replace("\n", "\n  "))

        with Broker(home, grants={"fs.read": READ}) as broker:
            same(ok(broker, ["cat", "report.md"]), b"final\n")
            for argv, stdin in [(["put", "report.md"], b"x"), (["mkdir", "d"], None),
                                (["edit", "report.md", "--old", "final", "--new", "x"], None), (["rm", "report.md"], None),
                                (["rm", "-r", "scripts"], None), (["mv", "report.md", "r.md"], None)]:
                stdout, response = broker.run(argv, stdin)
                outcome = outcome_of(response)
                assert stdout == b"" and outcome["type"] == "rendered", response
                assert outcome["status"] == 127, response
                assert "fs.write isn't granted in this chat" in outcome["stderr"], response
                print(f"a grant of fs.read alone: fs {' '.join(argv)}: exit 127: {outcome['stderr'].strip()}")
            stdout, _, status, _ = same_without_prefix(broker, ["ls", "-l"])
            assert status == 0 and b"report.md" in stdout, stdout
            print("  ls -l answers as fs ls -l")
            same(ok(broker, ["cat", "scripts/lib/stats.py"]), b"print(sum(range(10)))\n")
            same(ok(broker, ["cat", "report.md"]), b"final\n")
            print("  and report.md is unchanged")
        print(f"puts sent again after the broker lost their stdin: {RETRIES['count']}")
    finally:
        temporary.cleanup()


if __name__ == "__main__":
    try:
        main()
    except (AssertionError, OSError, subprocess.TimeoutExpired) as error:
        print(f"broker verification failed: {error}", file=sys.stderr)
        raise SystemExit(1)
