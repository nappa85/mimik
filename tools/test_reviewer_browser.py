"""Unit tests of the pure helpers in tools/reviewer_browser.py (no browser, no server)."""

import json
import re
import shutil
import socket
import ssl
import sys
import tempfile
import threading
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))

import reviewer_browser as browser  # noqa: E402

HOST = "reviewer-fake.example"


def mistral_body(page, model="synthetic model"):
    units = json.dumps({"pdf_page": page, "extracted_page": {"children": []}})
    return {
        "model": model,
        "messages": [
            {"role": "system", "content": "the fixed instruction"},
            {
                "role": "user",
                "content": [
                    {"type": "text", "text": units},
                    {
                        "type": "image_url",
                        "image_url": {"url": "data:image/png;base64,AAAA"},
                    },
                ],
            },
        ],
    }


class RequestedPageTests(unittest.TestCase):
    def test_the_page_comes_from_the_user_text_part(self):
        self.assertEqual(browser.requested_page(mistral_body(3)), 3)
        self.assertEqual(browser.requested_page(mistral_body(1)), 1)

    def test_a_body_without_a_page_gives_none(self):
        self.assertIsNone(browser.requested_page({"messages": []}))
        no_page = mistral_body(2) | {"messages": [{"role": "user", "content": "text"}]}
        self.assertIsNone(browser.requested_page(no_page))


class ReplyTests(unittest.TestCase):
    def test_the_findings_cite_the_page_s_first_text_unit(self):
        findings = browser.findings_for(2)
        self.assertEqual(findings["issues"][0]["block_id"], "/page/1/Text/1")
        self.assertEqual(findings["needs_visual_review"], False)
        json.dumps(findings)  # the reply text must be JSON-serialisable

    def test_the_chat_reply_carries_the_findings_text_and_the_model(self):
        reply = browser.chat_reply(json.dumps(browser.findings_for(3)), "m <b>")
        self.assertEqual(reply["model"], "m <b>")
        self.assertEqual(reply["choices"][0]["message"]["content"][0]["type"], "text")
        self.assertIn("issues", json.loads(reply["choices"][0]["message"]["content"][0]["text"]))


class ParseJobTests(unittest.TestCase):
    RUNNING = (
        "<p>Job #7: <strong>running</strong> · 1 / 2 pages done.</p>"
        "<ul><li>PDF page 2 (page #2): running</li>"
        "<li>PDF page 3 (page #3): pending</li></ul>"
    )
    ENDED = (
        "<p>Job #7: <strong>failed</strong> — cancelled · 1 / 2 pages done.</p>"
        "<ul><li>PDF page 1 (page #1): failed — the provider failed (HTTP 5xx)</li>"
        "<li>PDF page 2 (page #2): succeeded</li></ul>"
    )

    def test_a_running_job_page_parses_with_its_meta_refresh(self):
        state = browser.parse_job(self.RUNNING)
        self.assertEqual(
            state,
            {
                "id": 7,
                "state": "running",
                "reason": None,
                "done": 1,
                "total": 2,
                "pages": [
                    {"pdf_page": 2, "page_id": 2, "state": "running", "failure": None},
                    {"pdf_page": 3, "page_id": 3, "state": "pending", "failure": None},
                ],
            },
        )

    def test_an_ended_job_page_parses_its_reason_and_failures(self):
        state = browser.parse_job(self.ENDED)
        self.assertEqual(state["state"], "failed")
        self.assertEqual(state["reason"], "cancelled")
        self.assertEqual(state["pages"][0]["failure"], "the provider failed (HTTP 5xx)")
        self.assertEqual(state["pages"][1]["state"], "succeeded")

    def test_a_page_without_a_job_parses_to_none(self):
        self.assertIsNone(browser.parse_job("<p>No review job exists for this source.</p>"))


class SyntheticBundleTests(unittest.TestCase):
    def test_the_png_is_a_valid_rgb_image(self):
        png = browser.png_bytes(20, 30, 41)
        self.assertEqual(png[:8], b"\x89PNG\r\n\x1a\n")
        self.assertEqual(png[-12:], b"\x00\x00\x00\x00IEND\xaeB`\x82")
        width, height = 20, 30
        ihdr_length = int.from_bytes(png[8:12], "big")
        self.assertEqual(png[12:16], b"IHDR")
        expected = bytes([0, 0, 0, width, 0, 0, 0, height, 8, 2, 0, 0, 0])
        self.assertEqual(png[16 : 16 + ihdr_length][:13], expected)

    def test_the_pdf_points_its_xref_at_the_table(self):
        pdf = browser.make_pdf([(200, 300)] * 3)
        self.assertTrue(pdf.startswith(b"%PDF-1.5\n"))
        match = re.search(rb"startxref\n(\d+)\n%%EOF\n$", pdf)
        self.assertIsNotNone(match)
        offset = int(match.group(1))
        self.assertEqual(pdf[offset : offset + 4], b"xref")
        self.assertIn(b"/Count 3", pdf)
        self.assertIn(b"/Type /Catalog", pdf)

    def test_the_bundle_hashes_and_trees_line_up(self):
        with tempfile.TemporaryDirectory() as temp:
            bundle, pdf = browser.make_bundle(Path(temp))
            manifest = json.loads((bundle / "bundle.json").read_bytes())
            raw = (bundle / "source.json").read_bytes()
            self.assertEqual(manifest["source_sha256"], browser.sha256_hex(pdf.read_bytes()))
            self.assertEqual(manifest["extraction_sha256"], browser.sha256_hex(raw))
            self.assertEqual([page["pdf_page"] for page in manifest["pages"]], [1, 2, 3])
            tree = json.loads(raw)
            self.assertEqual(len(tree["children"]), 3)
            for index, page_node in enumerate(tree["children"]):
                self.assertEqual(page_node["id"], f"/page/{index}/Page/0")
                self.assertEqual(page_node["block_type"], "Page")
                units = manifest["pages"][index]["units"]
                self.assertEqual(
                    [child["id"] for child in page_node["children"]],
                    [unit["id"] for unit in units],
                )
            for page in manifest["pages"]:
                png = (bundle / f"page-{page['pdf_page']}.png").read_bytes()
                self.assertEqual(page["image_sha256"], browser.sha256_hex(png))
                self.assertTrue(png.startswith(b"\x89PNG\r\n\x1a\n"))

    def test_one_unit_carries_escaped_and_raw_markup(self):
        with tempfile.TemporaryDirectory() as temp:
            bundle, _ = browser.make_bundle(Path(temp))
            tree = json.loads((bundle / "source.json").read_bytes())
            page_two = tree["children"][1]["children"]
            self.assertIn(browser.UNIT_MARKUP, page_two[1]["html"])
            self.assertIn(browser.UNIT_RAW_MARKUP, page_two[1]["html"])
            self.assertNotIn(browser.UNIT_MARKUP, page_two[0]["html"])
            self.assertNotIn(browser.UNIT_RAW_MARKUP, page_two[0]["html"])


@unittest.skipUnless(shutil.which("openssl"), "the throwaway certificates need the openssl CLI")
class OpensslCertTests(unittest.TestCase):
    def test_the_generated_pair_verifies_over_a_loopback_tls_handshake(self):
        with tempfile.TemporaryDirectory() as temp:
            ca_path, leaf_path, key_path = browser.generate_certs(HOST, Path(temp))
            for path in (ca_path, leaf_path, key_path):
                self.assertTrue(path.exists())
                self.assertIn("-----BEGIN", path.read_text())
            server_context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
            server_context.load_cert_chain(str(leaf_path), str(key_path))
            server_context.set_alpn_protocols(["http/1.1"])
            listener = socket.socket()
            listener.bind(("127.0.0.1", 0))
            listener.listen(2)
            port = listener.getsockname()[1]

            def serve():
                for _ in range(2):
                    connection, _ = listener.accept()
                    try:
                        server_context.wrap_socket(connection, server_side=True).close()
                    except OSError:
                        pass

            threading.Thread(target=serve, daemon=True).start()
            client = ssl.create_default_context(cafile=str(ca_path))
            client.set_alpn_protocols(["http/1.1"])
            with socket.create_connection(("127.0.0.1", port), timeout=15) as raw:
                with client.wrap_socket(raw, server_hostname=HOST) as tls:
                    self.assertEqual(tls.selected_alpn_protocol(), "http/1.1")
            with self.assertRaises(ssl.SSLCertVerificationError):
                with socket.create_connection(("127.0.0.1", port), timeout=15) as raw:
                    with client.wrap_socket(raw, server_hostname="other.example"):
                        pass
            listener.close()

    def test_generate_certs_fails_clearly_without_openssl(self):
        with tempfile.TemporaryDirectory() as temp:
            with mock.patch.object(browser.shutil, "which", return_value=None):
                with self.assertRaises(AssertionError) as caught:
                    browser.generate_certs(HOST, Path(temp))
            self.assertIn("openssl is missing", str(caught.exception))


if __name__ == "__main__":
    unittest.main()
