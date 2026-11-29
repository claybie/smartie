"""Exercise an actual Portage merge inside a disposable Gentoo container."""

import bz2
import os
from pathlib import Path
import pty
import select
import subprocess
import time


assert os.environ.get("SLR_GENTOO_TEST_CONTAINER") == "1"
binary = os.environ.get("SLR_BINARY", "/tmp/slr")
repo = Path("/var/db/repos/slr-test")
for directory in ("metadata", "profiles/test", "eclass", "app-test/example"):
    (repo / directory).mkdir(parents=True, exist_ok=True)
(repo / "metadata/layout.conf").write_text("masters =\nuse-manifests = false\n")
(repo / "profiles/repo_name").write_text("slr-test\n")
(repo / "profiles/categories").write_text("app-test\n")
(repo / "profiles/arch.list").write_text("amd64\n")
(repo / "profiles/test/eapi").write_text("8\n")
(repo / "profiles/test/make.defaults").write_text('ARCH="amd64"\nACCEPT_KEYWORDS="~amd64"\n')
(repo / "eclass/git-r3.eclass").write_text(
    'PROPERTIES+=" live"\nEXPORT_FUNCTIONS src_unpack\n'
    'git-r3_src_unpack() { mkdir -p "${S}" || die; '
    'export EGIT_VERSION="$(cat /tmp/slr-tip)"; }\n'
)
(repo / "app-test/example/example-9999.ebuild").write_text(
    'EAPI=8\ninherit git-r3\nDESCRIPTION="integration test"\n'
    'SLOT="0"\nKEYWORDS="~amd64"\nEGIT_REPO_URI="https://example.test/x.git"\n'
    'src_install() { insinto /usr/share/slr-test; '
    'echo installed > "${T}/payload" || die; doins "${T}/payload"; }\n'
)
conf = Path("/etc/portage/repos.conf/slr-test.conf")
conf.parent.mkdir(parents=True, exist_ok=True)
conf.write_text(f"[DEFAULT]\nmain-repo = slr-test\n[slr-test]\nlocation = {repo}\n")
profile = Path("/etc/portage/make.profile")
if profile.is_symlink():
    profile.unlink()
profile.symlink_to(repo / "profiles/test")
Path("/etc/portage/make.conf").write_text(
    'FEATURES="-sandbox -usersandbox -network-sandbox userpriv"\n'
    'EMERGE_DEFAULT_OPTS="--update --noreplace"\n'
)
git = Path("/usr/local/bin/git")
git.write_text('#!/bin/sh\nprintf "%s\\tHEAD\\n" "$(cat /tmp/slr-tip)"\n')
git.chmod(0o755)
tip = Path("/tmp/slr-tip")
tip.write_text("a" * 40 + "\n")
subprocess.run(
    ["/usr/bin/emerge", "--ignore-default-opts", "--nodeps", "app-test/example"],
    check=True,
)

tip.write_text("b" * 40 + "\n")
master, slave = pty.openpty()
process = subprocess.Popen(
    [binary, "--noreplace", "app-test/example"],
    stdin=slave, stdout=slave, stderr=slave,
)
os.close(slave)
output = bytearray()
answered_wrapper = False
answered_portage = False
deadline = time.monotonic() + 120
while True:
    if time.monotonic() > deadline:
        process.kill()
        raise RuntimeError(output.decode(errors="replace"))
    if not select.select([master], [], [], 1)[0]:
        continue
    try:
        chunk = os.read(master, 8192)
    except OSError:
        break
    if not chunk:
        break
    output.extend(chunk)
    if not answered_wrapper and b"live packages from source? [y/N]" in output:
        os.write(master, b"y\n")
        answered_wrapper = True
    if not answered_portage and b"Would you like to merge these packages?" in output:
        os.write(master, b"y\n")
        answered_portage = True
os.close(master)
process.wait(timeout=120)
text = output.decode(errors="replace")
assert process.returncode == 0, text
assert "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa -> bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb" in text, text
installed = bz2.decompress(Path("/var/db/pkg/app-test/example-9999/environment.bz2").read_bytes())
assert b"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb" in installed, text
print("Gentoo actual merge and rebuild passed")