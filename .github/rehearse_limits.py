"""Run the daily script on packages that fail in every way it has to survive.

python3 rehearse_limits.py             # all of them, about seven minutes
python3 rehearse_limits.py hangs       # only the one that hangs, to cancel it by hand

Run it from the repository's root, on Linux. It adds test files to sdks/python/tests and removes them again.
"""
import importlib.util
import os
import subprocess
import sys
import time
from pathlib import Path

SDK = Path("sdks/python").resolve()
spec = importlib.util.spec_from_file_location("newest", SDK / "scripts/newest_packages.py")
newest = importlib.util.module_from_spec(spec)
spec.loader.exec_module(newest)

START = '''
import atexit, os, signal, subprocess, sys, time

def note():
    """Write down every process this one has started, with its session."""
    listing = subprocess.run(["ps", "-o", "pid=,sid=,args=", "--ppid", str(os.getpid())], capture_output=True, text=True)
    with open(os.environ["STARTED"], "a") as file:
        file.writelines(line + "\\n" for line in listing.stdout.splitlines() if "--ppid" not in line)
'''
TESTS = {
    "every_test_fails": '''
def test_a():
    assert 1 == 2

def test_b():
    raise TypeError("takes 4 positional arguments but 5 were given")
''',
    "report_is_cut": '''
def test_passes(request):
    path = request.config.option.xmlpath
    atexit.register(lambda: os.truncate(path, 100))
''',
    "leaves_processes": '''
def test_passes_and_leaves_processes():
    subprocess.Popen(["sleep", "1001"])
    if os.fork() == 0:
        time.sleep(1002)
        os._exit(0)
    note()
''',
    "slow_test": '''
def test_takes_too_long():
    subprocess.Popen(["sleep", "1003"])
    note()
    time.sleep(1004)

def test_after_it():
    pass
''',
    "hangs": '''
import asyncio
from pathlib import Path
from mcp.client.stdio import StdioServerParameters, stdio_client

async def hang():
    """With an MCP server open, which the mcp package starts in a session of its own."""
    server = StdioServerParameters(command=sys.executable, args=[str(Path(__file__).with_name("mcp_stdio_server.py"))])
    async with stdio_client(server):
        subprocess.Popen(["sleep", "1005"])
        note()
        time.sleep(1006)

def test_hangs_and_ignores_its_own_limit():
    signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGALRM})
    asyncio.run(hang())
''',
}
PACKAGES = {
    "mcp": ["mcp"],
    "struct-has-no-such-package": [],
    "toml": [],
    "idna": ["zz_every_test_fails"],
    "six": ["zz_report_is_cut"],
    "certifi": ["zz_leaves_processes"],
    "attrs": ["zz_slow_test"],
    "packaging": ["zz_hangs"],
    "langgraph": ["langgraph"],
}


def main(only: list[str]) -> int:
    started = Path(os.environ.setdefault("STARTED", "/tmp/started-by-the-tests")).resolve()
    files = {SDK / f"tests/test_zz_{name}.py": START + code for name, code in TESTS.items()}
    newest.PACKAGES = {k: v for k, v in PACKAGES.items() if not only or any(o in file for o in only for file in v)}
    newest.KNOWN = {}  # So mcp's known failures count as new ones.
    look_up, run = newest.newest_release, newest.run_tests
    newest.newest_release = lambda name: "999" if name == "toml" else look_up(name)
    seen = []

    def timed(package, version, junit):
        started.unlink(missing_ok=True)
        start = time.monotonic()
        code = run(package, version, junit)
        seconds = time.monotonic() - start
        time.sleep(1)
        lines = started.read_text().splitlines() if started.exists() else []
        left = [line for line in lines if Path(f"/proc/{line.split()[0]}").exists()]
        own = sum(line.split()[0] == line.split()[1] for line in lines)
        seen.append(f"{package}: {seconds:.0f} s, exit code {code}, started {len(lines)} processes to keep running"
                    f"{f' ({own} in its own session)' if own else ''}, {len(left)} still there{''.join(chr(10) + '  ' + line for line in left)}")
        return code

    newest.run_tests = timed
    for file, code in files.items():
        file.write_text(code)
    try:
        result = newest.main([])
    finally:
        for file in files:
            file.unlink()
    print("\n" + "\n".join(seen) + f"\nThe script's own exit code: {result}")
    return result


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
