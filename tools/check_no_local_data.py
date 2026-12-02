"""D12: no tracked file and no packaged archive holds local data.

Catalogue rows are manual-derived local data (decision D12), like the source tables they sit
next to. Fixtures and packages may hold only synthetic catalogue documents. This check refuses,
in the tracked files of a git checkout and in each given archive (.tar.gz, .crate), and inside
any archive nested in them (gzip, bzip2, xz, tar, zip; other compressed formats are refused):

- any SQLite database, write-ahead log or rollback journal (local data of any kind);
- any catalogue document or draft, whatever the file's name (JSON with a top-level
  ``catalogue_id``; drafts are read from any file of at most 4 MiB), other than the synthetic
  schema example, which must stay on the synthetic game;
- any SQL that inserts into a local-data table (a dump) outside `migrations/` and code.

Binary files (a NUL byte in the first 8 KiB, such as the release executable, which holds its
own SQL) are checked for the SQLite magics only.

A nested member decompressing past 256 MiB, or unreadable (corrupt, encrypted), is refused too.
Pre-POSIX (v7) tar members nested in an archive are read as one file, not member by member.
Fixtures written inline in Rust or Python code are out of its reach: they are synthetic by
review (D12).
"""

import argparse
import bz2
import gzip
import io
import json
import lzma
import re
import subprocess
import sys
import tarfile
import zipfile
import zlib
from pathlib import Path, PurePosixPath

SQLITE_MAGICS = (
    b"SQLite format 3\x00",  # a database
    b"\x37\x7f\x06\x82",  # a write-ahead log
    b"\x37\x7f\x06\x83",
    b"\xd9\xd5\x05\xf9\x20\xa1\x63\xd7",  # a rollback journal
)
# The one catalogue document that ships: the schema's synthetic example.
ALLOWED_CATALOGUES = {"schemas/catalogue-example.json": "synthetic-game"}
# The largest draft `import-catalogue-draft` admits (`catalogues::decode::MAX_BYTES`).
MAX_DRAFT_BYTES = 4 * 1024 * 1024
LOCAL_INSERT = re.compile(
    rb"(?:INSERT\s+(?:OR\s+\w+\s+)?|REPLACE\s+)INTO\s+"
    rb"(?:[\"`\[]?main[\"`\]]?\.)?[\"`\[]?"
    rb"(?:catalogue|source|definition_|private_sheet|campaign|account|registry_|auth_sessions"
    rb"|assistant_|master_sheet_seen|reviewer_settings|character|legacy_ruleset_aliases"
    rb"|pdf_store)",
    re.IGNORECASE,
)
# SQL in code is test or production code, read by review; migrations create the schema.
SQL_EXEMPT_SUFFIXES = (".rs", ".py")
UNREADABLE_COMPRESSION = {
    b"\x28\xb5\x2f\xfd": "zstd",
    b"7z\xbc\xaf\x27\x1c": "7z",
    b"Rar!\x1a\x07": "rar",
}
MAX_DEPTH = 3
# The most one nested member may decompress to: a larger one is refused, not read.
MAX_MEMBER_BYTES = 256 * 1024 * 1024
ARCHIVE_ERRORS = (
    ValueError,
    OSError,
    EOFError,
    RuntimeError,
    NotImplementedError,
    lzma.LZMAError,
    zlib.error,
    zipfile.BadZipFile,
    tarfile.TarError,
)
# Long enough magics that a text file is not taken for a stream: gzip's with its only method
# (deflate), bzip2's with a block size and the first block's signature.
STREAMS = (
    (re.compile(rb"\x1f\x8b\x08"), lambda raw: gzip.GzipFile(fileobj=raw)),
    (re.compile(rb"BZh[1-9]1AY&SY"), bz2.BZ2File),
    (re.compile(rb"\xfd7zXZ\x00"), lzma.LZMAFile),
)


def bounded(stream) -> bytes:
    data = stream.read(MAX_MEMBER_BYTES + 1)
    if len(data) > MAX_MEMBER_BYTES:
        raise ValueError(f"a member decompressing past {MAX_MEMBER_BYTES // (1024 * 1024)} MiB")
    return data


def finding(name: str, data: bytes) -> str | None:
    """The reason `name` (a path relative to the checkout or archive root) is refused, for
    the file itself (nested archives are opened by `findings`)."""
    if data.startswith(SQLITE_MAGICS):
        return f"{name}: an SQLite database, log or journal"
    if b"\x00" in data[:8192]:
        # A binary (the release executable holds its own SQL); databases are caught above.
        return None
    exempt = name.startswith("migrations/") or name.endswith(SQL_EXEMPT_SUFFIXES)
    if not exempt and LOCAL_INSERT.search(data):
        return f"{name}: SQL inserting into a local-data table"
    if len(data) > MAX_DRAFT_BYTES or not data.lstrip(b"\xef\xbb\xbf \t\r\n").startswith(b"{"):
        return None
    try:
        document = json.loads(data)
    except (UnicodeDecodeError, ValueError):
        return None
    if not isinstance(document, dict) or "catalogue_id" not in document:
        return None
    game = ALLOWED_CATALOGUES.get(name)
    if game is None:
        return f"{name}: a catalogue document outside the synthetic schema example"
    if document.get("game_id") != game:
        return f"{name}: the schema example names game {document.get('game_id')!r}, not {game!r}"
    return None


def tar_members(data: bytes):
    if not (len(data) > 262 and data[257:262] == b"ustar"):
        return None
    with tarfile.open(fileobj=io.BytesIO(data)) as archive:
        return [
            (m.name, bounded(archive.extractfile(m))) for m in archive.getmembers() if m.isfile()
        ]


def nested(data: bytes):
    """The members of `data` when it is an archive or compressed file, else None; raises
    ValueError for a compressed format this check cannot read."""
    for magic, kind in UNREADABLE_COMPRESSION.items():
        if data.startswith(magic):
            raise ValueError(f"a {kind} archive, which this check cannot read")
    if data.startswith(b"PK\x03\x04"):
        with zipfile.ZipFile(io.BytesIO(data)) as archive:
            return [
                (i.filename, bounded(archive.open(i))) for i in archive.infolist() if not i.is_dir()
            ]
    for magic, opener in STREAMS:
        if magic.match(data):
            with opener(io.BytesIO(data)) as stream:
                inner = bounded(stream)
            return tar_members(inner) or [("(decompressed)", inner)]
    return tar_members(data)


def findings(name: str, data: bytes, depth: int = 0) -> list[str]:
    """`finding` for the file and, recursively, for the members of a nested archive."""
    own = finding(name, data)
    found = [own] if own else []
    try:
        members = nested(data)
    except ARCHIVE_ERRORS as why:
        return [*found, f"{name}: {why}"]
    if members is None:
        return found
    if depth >= MAX_DEPTH:
        return [*found, f"{name}: archives nested deeper than {MAX_DEPTH}"]
    for member, inner in members:
        found += findings(f"{name}!{member}", inner, depth + 1)
    return found


def archive_members(path: Path):
    """(relative name, bytes) of each regular file, without the archive's top folder."""
    with tarfile.open(path, "r:*") as archive:
        for member in archive:
            if not member.isfile():
                continue
            parts = PurePosixPath(member.name).parts
            name = "/".join(parts[1:]) if len(parts) > 1 else member.name
            handle = archive.extractfile(member)
            yield name, handle.read() if handle else b""


def tracked_files(root: Path):
    listed = subprocess.run(
        # The checkout may belong to another user (CI's container runs as root).
        ["git", "-c", f"safe.directory={root.resolve()}", "-C", str(root), "ls-files", "-z"],
        check=True,
        capture_output=True,
    ).stdout
    for name in filter(None, listed.decode().split("\0")):
        path = root / name
        if path.is_file() and not path.is_symlink():
            yield name, path.read_bytes()


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--git", type=Path, help="a checkout whose tracked files are checked")
    parser.add_argument("archives", nargs="*", type=Path)
    args = parser.parse_args(argv)
    if args.git is None and not args.archives:
        parser.error("nothing to check")
    found = []
    if args.git is not None:
        for name, data in tracked_files(args.git):
            found += [f"tracked {why}" for why in findings(name, data)]
    for archive in args.archives:
        for name, data in archive_members(archive):
            found += [f"{archive.name}: {why}" for why in findings(name, data)]
    for line in found:
        print(line, file=sys.stderr)
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main())
