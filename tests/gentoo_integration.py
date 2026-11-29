"""Run only inside a disposable Gentoo container."""

import bz2
import os
from pathlib import Path
import pty
import shutil
import subprocess


assert os.environ.get("SLR_GENTOO_TEST_CONTAINER") == "1"
binary = os.environ.get("SLR_BINARY", "/tmp/slr")

repo = Path("/var/db/repos/slr-test")
(repo / "metadata").mkdir(parents=True, exist_ok=True)
(repo / "profiles").mkdir(exist_ok=True)
(repo / "metadata/layout.conf").write_text("masters =\n")
(repo / "profiles/repo_name").write_text("slr-test\n")
(repo / "profiles/categories").write_text("app-test\n")
ebuild = repo / "app-test/example/example-9999.ebuild"
ebuild.parent.mkdir(parents=True, exist_ok=True)
ebuild.write_text('EAPI=8\ninherit git-r3\nEGIT_REPO_URI="https://example.test/x.git"\n')
conf = Path("/etc/portage/repos.conf/slr-test.conf")
conf.parent.mkdir(parents=True, exist_ok=True)
conf.write_text(f"[slr-test]\nlocation = {repo}\n")
Path("/etc/portage/make.conf").write_text('FEATURES="userpriv"\nEGIT_OVERRIDE_BRANCH_X="next"\n')

pkg = Path("/var/db/pkg/app-test/example-9999")
pkg.mkdir(parents=True, exist_ok=True)
for name, data in {
    "INHERITED": "git-r3\n",
    "SLOT": "0\n",
    "repository": "slr-test\n",
    "EAPI": "8\n",
    "example-9999.ebuild": ebuild.read_text(),
}.items():
    (pkg / name).write_text(data)
(pkg / "environment.bz2").write_bytes(bz2.compress((
    'declare -x EGIT_VERSION="' + "a" * 40 + '"\n'
    'declare -a EGIT_REPO_URI=([0]="https://example.test/x.git" [1]="https://backup.test/x.git")\n'
    'declare -x EGIT_BRANCH="main"\n'
).encode()))

real_emerge = Path("/usr/bin/emerge")
real_emerge.rename("/usr/bin/emerge.slr-test-original")
real_emerge.write_text('#!/bin/sh\nprintf "%s\\n" "$*" >> /tmp/slr-emerge-calls\nexit 0\n')
real_emerge.chmod(0o755)
git = Path("/usr/local/bin/git")
git.write_text(
    '#!/bin/sh\nid -u > /tmp/slr-git-uid\n'
    'printf "%s\\trefs/heads/next\\n" bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\n'
)
git.chmod(0o755)

result = subprocess.run([binary, "--version"], text=True, capture_output=True, check=True)
assert "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb" in result.stderr, result.stderr
assert "rebuild not offered" in result.stderr, result.stderr
assert Path("/tmp/slr-git-uid").read_text().strip() == "250"

# The wrapper must read the database under the root selected by emerge.
alternate = Path("/tmp/slr-alt/var/db/pkg/app-test/example-9999")
alternate.parent.mkdir(parents=True)
shutil.copytree(pkg, alternate)
data = bz2.decompress((alternate / "environment.bz2").read_bytes())
(alternate / "environment.bz2").write_bytes(bz2.compress(data.replace(b"a" * 40, b"c" * 40)))
result = subprocess.run(
    [binary, "--root=/tmp/slr-alt", "--version"], text=True, capture_output=True, check=True
)
assert "c" * 40 + " -> " + "b" * 40 in result.stderr, result.stderr

# A failed check is a reason to offer a rebuild, even without a known new ID.
git.write_text("#!/bin/sh\nexit 1\n")
master, slave = pty.openpty()
process = subprocess.Popen(
    [binary, "--ask", "app-test/example"],
    stdin=slave, stderr=slave, stdout=subprocess.PIPE, text=True,
)
os.close(slave)
os.write(master, b"y\n")
output = bytearray()
while True:
    try:
        chunk = os.read(master, 8192)
    except OSError:
        break
    if not chunk:
        break
    output.extend(chunk)
os.close(master)
process.wait(timeout=30)
assert process.returncode == 0, output.decode(errors="replace")
assert "unknown:" in output.decode(errors="replace")
calls = Path("/tmp/slr-emerge-calls").read_text().splitlines()
assert len(calls) == 4, calls
assert "--ignore-default-opts" in calls[-1] and "--oneshot" in calls[-1], calls
assert "~app-test/example-9999:0::slr-test" in calls[-1], calls

# An ebuild changed after installation is an uncertain check.
ebuild.write_text(ebuild.read_text() + "# changed\n")
result = subprocess.run([binary, "--version"], text=True, capture_output=True, check=True)
assert "current ebuild differs" in result.stderr, result.stderr
print("Gentoo integration checks passed")