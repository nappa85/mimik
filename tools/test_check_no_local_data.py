import gzip
import io
import json
import subprocess
import tarfile
import tempfile
import unittest
import zipfile
from pathlib import Path

import check_no_local_data as check

EXAMPLE = json.dumps({"catalogue_id": "spells", "game_id": "synthetic-game"}).encode()


def archive(path: Path, files: dict[str, bytes]) -> Path:
    with tarfile.open(path, "w:gz") as out:
        for name, data in files.items():
            info = tarfile.TarInfo(f"mimik-0.1.0/{name}")
            info.size = len(data)
            out.addfile(info, io.BytesIO(data))
    return path


class Finding(unittest.TestCase):
    def test_a_database_is_refused_whatever_its_name(self):
        self.assertIn("SQLite", check.finding("docs/notes.txt", b"SQLite format 3\x00rest"))

    def test_a_catalogue_document_is_refused_outside_the_example(self):
        why = check.finding("tests/data/spells.json", EXAMPLE)
        self.assertIn("catalogue document", why)

    def test_the_synthetic_example_passes_and_a_real_game_in_it_does_not(self):
        self.assertIsNone(check.finding("schemas/catalogue-example.json", EXAMPLE))
        real = json.dumps({"catalogue_id": "spells", "game_id": "mork-borg"}).encode()
        self.assertIn("mork-borg", check.finding("schemas/catalogue-example.json", real))

    def test_other_json_and_text_pass(self):
        self.assertIsNone(check.finding("schemas/catalogue-v1.json", b'{"$id": "x"}'))
        self.assertIsNone(check.finding("a.json", b"[1, 2]"))
        self.assertIsNone(check.finding("a.json", b"not json"))
        self.assertIsNone(check.finding("src/lib.rs", b'"catalogue_id": "x"'))


class Beyond(unittest.TestCase):
    def test_a_draft_is_found_whatever_its_name(self):
        for name in ("spells.draft", "notes.txt", "README"):
            self.assertIn("catalogue document", check.finding(name, EXAMPLE), name)

    def test_logs_journals_and_dumps_are_refused(self):
        self.assertIn("SQLite", check.finding("x-wal", b"\x37\x7f\x06\x82rest"))
        self.assertIn("SQLite", check.finding("x-journal", b"\xd9\xd5\x05\xf9\x20\xa1\x63\xd7"))
        dump = b'BEGIN;\nINSERT INTO "catalogue_entries" VALUES(1);\nCOMMIT;'
        self.assertIn("SQL", check.finding("backup.sql", dump))
        self.assertIn(
            "SQL", check.finding("docs/notes.md", b"insert or replace into sources values(1)")
        )
        for sql in (
            b"INSERT INTO character_rulesets VALUES(1)",
            b"insert into legacy_ruleset_aliases values(1)",
            b"REPLACE INTO sources VALUES(1)",
            b'INSERT INTO "main"."pdf_store_identity" VALUES(1)',
        ):
            self.assertIn("SQL", check.finding("dump.txt", sql), sql)
        self.assertIsNone(check.finding("migrations/050.sql", dump))
        self.assertIsNone(check.finding("src/tests.rs", dump))
        # The release executable holds its own SQL: binaries get the database magics only.
        self.assertIsNone(check.finding("mimik", b"\x7fELF\x02\x01\x00" + dump))

    def test_nested_archives_are_opened_and_unreadable_ones_refused(self):
        inner = io.BytesIO()
        with zipfile.ZipFile(inner, "w") as z:
            z.writestr("deep/spells.dat", EXAMPLE)
        packed = gzip.compress(inner.getvalue())
        found = check.findings("fixtures/pack.bin", packed)
        self.assertEqual(len(found), 1, found)
        self.assertIn("deep/spells.dat: a catalogue document", found[0])
        self.assertIn("zstd", check.findings("x.zst", b"\x28\xb5\x2f\xfdrest")[0])
        self.assertEqual(check.findings("plain.gz", gzip.compress(b"hello")), [])

    def test_corrupt_and_lookalike_streams(self):
        corrupt = check.findings("bad.gz", b"\x1f\x8b\x08\x00" + b"\xff" * 40)
        self.assertEqual(len(corrupt), 1, corrupt)
        self.assertEqual(check.findings("notes.txt", b"BZh is how this note starts"), [])
        self.assertEqual(check.findings("notes.txt", b"\x1f\x8bA text"), [])

    def test_a_member_past_the_cap_is_refused_unread(self):
        saved = check.MAX_MEMBER_BYTES
        check.MAX_MEMBER_BYTES = 1000
        try:
            found = check.findings("big.gz", gzip.compress(b"x" * 5000))
        finally:
            check.MAX_MEMBER_BYTES = saved
        self.assertEqual(len(found), 1, found)
        self.assertIn("past", found[0])


class Main(unittest.TestCase):
    def test_archives_are_read_below_their_top_folder(self):
        with tempfile.TemporaryDirectory() as tmp:
            good = archive(Path(tmp, "good.tar.gz"), {"schemas/catalogue-example.json": EXAMPLE})
            bad = archive(Path(tmp, "bad.crate"), {"data/x.sqlite3": b"SQLite format 3\x00"})
            self.assertEqual(check.main([str(good)]), 0)
            self.assertEqual(check.main([str(good), str(bad)]), 1)

    def test_tracked_files_are_checked_and_untracked_ones_ignored(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            subprocess.run(["git", "init", "-q", str(root)], check=True)
            (root / "kept.txt").write_text("text")
            (root / "local.sqlite3").write_bytes(b"SQLite format 3\x00")
            subprocess.run(["git", "-C", str(root), "add", "kept.txt"], check=True)
            self.assertEqual(check.main(["--git", str(root)]), 0)
            subprocess.run(["git", "-C", str(root), "add", "local.sqlite3"], check=True)
            self.assertEqual(check.main(["--git", str(root)]), 1)

    def test_this_checkout_passes(self):
        self.assertEqual(check.main(["--git", str(Path(__file__).resolve().parent.parent)]), 0)


if __name__ == "__main__":
    unittest.main()
