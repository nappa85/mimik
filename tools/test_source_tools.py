import json
import tempfile
import unittest
from pathlib import Path

import suggestion_report
from source_bundle import digest, page_blocks, parse_pages, review_units, verify_bundle, write_json

try:
    from jsonschema import Draft202012Validator
except ImportError:
    Draft202012Validator = None

HAS_JSONSCHEMA = Draft202012Validator is not None


class SourceReviewTests(unittest.TestCase):
    def closed_findings(self, *, actions=True):
        """Hand-built findings in the closed emitted subset, like the producer's."""
        issue = {
            "block_id": "/page/29/Table/1",
            "kind": "text",
            "description": "Read image",
            "suggested_correction": "Advice",
        }
        if actions:
            issue["action"] = "correction"
        return {"summary": "Fixture", "needs_visual_review": True, "issues": [issue]}

    def test_model_origin_accepts_exact_importer_byte_boundary(self):
        for name in ("x" * 91, "é" * 45 + "x"):
            suggestion_report.validate_report_origin("reviewer", name)

    def setUp(self):
        self.page = {
            "id": "/page/29/Page/0",
            "block_type": "Page",
            "children": [
                {
                    "id": "/page/29/Table/1",
                    "block_type": "Table",
                    "polygon": [[0, 0], [1, 0], [1, 1], [0, 1]],
                    "html": "<table><tr><th>Die</th><th>Value</th></tr><tr><td>d6</td><td>−2</td></tr></table>",
                    "children": [],
                }
            ],
        }

    def test_page_numbering_and_table_regions_remain_unreviewed(self):
        self.assertEqual(parse_pages("28,30-33"), [28, 30, 31, 32, 33])
        pages = page_blocks({"children": [self.page]})
        self.assertEqual(list(pages), [30])
        units = review_units(self.page, 30)
        self.assertEqual(units[0]["block_type"], "Table")
        self.assertEqual(units[0]["state"], "unreviewed")
        self.assertIsNone(units[0]["printed_page"])
        self.assertTrue(units[0]["polygon"])
        for value in ["0", "5-2", "", "-1", "1,x"]:
            with self.assertRaises(ValueError):
                parse_pages(value)

    def test_modified_pdf_or_extraction_cannot_reuse_bundle_identity(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            pdf = root / "test.pdf"
            pdf.write_bytes(b"fixture pdf identity")
            bundle = root / "bundle"
            bundle.mkdir()
            write_json(bundle / "source.json", {"children": [self.page]})
            write_json(
                bundle / "manifest.json",
                {
                    "schema_version": 1,
                    "status": "extracted_unreviewed",
                    "source_sha256": digest(pdf),
                    "artifact_sha256": {"source.json": digest(bundle / "source.json")},
                },
            )
            verify_bundle(bundle, pdf)
            (bundle / "source.json").write_text("changed", encoding="utf-8")
            with self.assertRaises(ValueError):
                verify_bundle(bundle, pdf)

    def test_changed_pdf_and_unsupported_manifest_identity_are_rejected(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            pdf = root / "source.pdf"
            pdf.write_bytes(b"source fixture")
            bundle = root / "bundle"
            bundle.mkdir()
            write_json(bundle / "source.json", {"children": [self.page]})
            good = {
                "schema_version": 1,
                "status": "extracted_unreviewed",
                "source_sha256": digest(pdf),
                "artifact_sha256": {"source.json": digest(bundle / "source.json")},
            }
            for field, value in [
                ("schema_version", 2),
                ("status", "reviewed"),
                ("source_sha256", "invalid"),
            ]:
                write_json(bundle / "manifest.json", dict(good, **{field: value}))
                with self.assertRaises(ValueError):
                    verify_bundle(bundle, pdf)
            write_json(bundle / "manifest.json", good)
            pdf.write_bytes(b"changed source fixture")
            with self.assertRaises(ValueError):
                verify_bundle(bundle, pdf)

    def test_bundle_must_hash_the_structured_artifact_the_reviewer_consumes(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            pdf = root / "source.pdf"
            pdf.write_bytes(b"dummy source")
            bundle = root / "bundle"
            bundle.mkdir()
            write_json(bundle / "source.json", {"children": [self.page]})
            for hashes in [{}, {"reading.md": "0" * 64}]:
                write_json(
                    bundle / "manifest.json",
                    {
                        "schema_version": 1,
                        "status": "extracted_unreviewed",
                        "source_sha256": digest(pdf),
                        "artifact_sha256": hashes,
                    },
                )
                with self.assertRaises(ValueError):
                    verify_bundle(bundle, pdf)

    def test_report_writer_refuses_overflow_including_failed_page_records(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "report.json"
            report = {
                "pages": [{"pdf_page": 1, "state": "failed", "error": "x" * (4 * 1024 * 1024)}]
            }
            with self.assertRaisesRegex(ValueError, "4 MiB"):
                suggestion_report.write_report(path, report)
            self.assertFalse(path.exists())

    def test_report_append_refuses_oversized_report_with_actionable_error(self):
        report = {"pages": []}
        record = {
            "pdf_page": 30,
            "state": "model_suggestions_not_verified",
            "findings": {
                "summary": "x" * (4 * 1024 * 1024),
                "issues": [],
                "needs_visual_review": True,
            },
        }
        with self.assertRaisesRegex(ValueError, "4 MiB"):
            suggestion_report.validate_report_append(report, record)

    def test_report_append_refuses_mistyped_returned_model_and_usage(self):
        report = {"pages": []}
        for field, value in (("returned_model", True), ("usage", [])):
            record = {"pdf_page": 31, "state": "failed", "error": "Fixture failure"}
            record[field] = value
            with self.subTest(field=field), self.assertRaisesRegex(ValueError, field):
                suggestion_report.validate_report_append(report, record)
        record = {
            "pdf_page": 31,
            "state": "failed",
            "error": "Fixture failure",
            "render_sha256": "c" * 64,
            "returned_model": None,
            "usage": {"tokens": 1},
        }
        suggestion_report.validate_report_append(report, record)

    def test_report_findings_accept_the_closed_subset_with_and_without_actions(self):
        for actions in (True, False):
            with self.subTest(actions=actions):
                findings = self.closed_findings(actions=actions)
                self.assertIs(
                    suggestion_report.validate_report_findings(findings, actions=actions), findings
                )
                nullable = self.closed_findings(actions=actions)
                nullable["issues"][0]["block_id"] = None
                nullable["issues"][0]["suggested_correction"] = None
                if actions:
                    nullable["issues"][0]["action"] = "note"
                suggestion_report.validate_report_findings(nullable, actions=actions)

    def test_report_findings_refuse_nul_and_blank_descriptions(self):
        for actions in (True, False):
            for value in ("", " \t", "\u2003", "x\0y", "x" * 5001):
                findings = self.closed_findings(actions=actions)
                findings["issues"][0]["description"] = value
                with (
                    self.subTest(actions=actions, description=repr(value)),
                    self.assertRaisesRegex(ValueError, "description"),
                ):
                    suggestion_report.validate_report_findings(findings, actions=actions)

    def test_report_findings_field_bounds(self):
        for actions in (True, False):
            for field, value in (
                ("suggested_correction", "x" * 20001),
                ("suggested_correction", "x\0y"),
                ("block_id", "é" * 257),
                ("block_id", "x\0y"),
            ):
                findings = self.closed_findings(actions=actions)
                findings["issues"][0][field] = value
                with (
                    self.subTest(actions=actions, field=field, length=len(value)),
                    self.assertRaisesRegex(ValueError, field),
                ):
                    suggestion_report.validate_report_findings(findings, actions=actions)

    def test_report_findings_require_the_closed_key_set_and_nullable_keys(self):
        for actions in (True, False):
            with self.subTest(actions=actions):
                good = self.closed_findings(actions=actions)
                suggestion_report.validate_report_findings(good, actions=actions)
                for field in ("block_id", "suggested_correction"):
                    invalid = json.loads(json.dumps(good))
                    del invalid["issues"][0][field]
                    with self.assertRaisesRegex(ValueError, "closed report schema"):
                        suggestion_report.validate_report_findings(invalid, actions=actions)
                with self.assertRaisesRegex(ValueError, "closed report schema"):
                    suggestion_report.validate_report_findings(
                        dict(good, unexpected="not allowed"), actions=actions
                    )
                invalid = json.loads(json.dumps(good))
                invalid["issues"][0]["unexpected"] = "not allowed"
                with self.assertRaisesRegex(ValueError, "closed report schema"):
                    suggestion_report.validate_report_findings(invalid, actions=actions)
                with self.assertRaisesRegex(ValueError, "closed report schema"):
                    suggestion_report.validate_report_findings(
                        dict(good, needs_visual_review="false"), actions=actions
                    )

    @unittest.skipUnless(HAS_JSONSCHEMA, "needs the jsonschema package")
    def test_suggestion_report_schema_files_match_model_and_v1_reports(self):
        schemas = Path(__file__).resolve().parents[1] / "schemas"
        v2 = Draft202012Validator(json.loads((schemas / "suggestion-report.v2.json").read_text()))
        report = {
            "schema_version": 2,
            "state": "model_suggestions_not_verified",
            "source_sha256": "a" * 64,
            "bundle_sha256": "b" * 64,
            "endpoint": "https://example.invalid",
            "requested_model": "fixture",
            "created_at": "2026-10-30T00:00:00Z",
            "pages": [
                {
                    "pdf_page": 30,
                    "state": "model_suggestions_not_verified",
                    "findings": self.closed_findings(),
                },
                {
                    "pdf_page": 31,
                    "state": "failed",
                    "error": "Fixture failure",
                    "render_sha256": "c" * 64,
                    "returned_model": None,
                    "usage": {"tokens": 1},
                },
            ],
        }
        v2.validate(report)
        for field in ("bundle_sha256", "action"):
            bad = json.loads(json.dumps(report))
            if field == "action":
                del bad["pages"][0]["findings"]["issues"][0][field]
            else:
                del bad[field]
            self.assertFalse(v2.is_valid(bad))
        report["schema_version"] = 1
        del report["bundle_sha256"]
        report["artifact_sha256"] = {"source.json": "d" * 64, "reading.md": "e" * 64}
        for issue in report["pages"][0]["findings"]["issues"]:
            del issue["action"]
        v1 = Draft202012Validator(json.loads((schemas / "suggestion-report.v1.json").read_text()))
        v1.validate(report)
        report["pages"][0]["unexpected"] = True
        self.assertFalse(v1.is_valid(report))


if __name__ == "__main__":
    unittest.main()
