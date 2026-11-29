"""Offline Chromium check of the in-app API reviewer against a fake HTTPS provider.

Run in mimik-browser (containers/browser.Dockerfile):
  python /checks/reviewer_browser.py /app/mimik-dev --fixture /fixture

A development build (the `dev-endpoint` feature, never a release) is started with
`--reviewer-dev-resolve`/`--reviewer-dev-ca` pointing at a throwaway loopback HTTPS fake of
the Mistral chat route (its CA and leaf certificate are generated at run time with the
browser image's `openssl` CLI): valid findings for most pages, one page answered with HTTP
500 whose body carries a marker string, and one slow reply so cancel can be exercised.
Synthetic data only, no network. At 1280 x 720 and 390 x 844, once with JavaScript and once
without:

1. settings: `/admin/reviewer` stores a dummy key and the model through the page; the page's
   readiness check is local validation (a key, a model and a valid base URL — it contacts
   nothing) and must pass; the key appears in no page or fetched response afterwards;
2. preview: the no-exclusion confirmation is required (no preview until it is ticked), then
   the header, and per page the image link (a PNG with `no-store`) and the unit JSON link
   (`application/json`);
3. send: the job page shows progress and refreshes; the failed page shows only the fixed
   message, never the marker;
4. save: the review screen shows the notice and the report's suggestions appear in the
   existing review screen;
5. discard works, then a second send is cancelled while the slow reply is pending: the page
   shows the cancelled state, then save keeps the succeeded pages;
6. without JavaScript, progress still advances through the meta refresh (waited on directly),
   and the Reload link is clicked while the job is surely running, followed by a real refresh
   of the still-running page;
7. throughout: no CSP violation, no console error (a busy region crop only when a crop really
   answered 503), no horizontal overflow, model and page text escaped.
"""

import argparse
import hashlib
import json
import re
import shutil
import sqlite3
import ssl
import struct
import subprocess
import sys
import tempfile
import threading
import time
import zlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import urljoin, urlsplit

from assist_demo import OWNER, create_accounts, demo_passwords, fresh_directory
from browser_smoke import CSP_PROBE, BusyCrops, crops_settled, no_overflow
from smoke_release import registry_cli, require, start, stop

ORIGIN = "http://127.0.0.1:3000"
# The fake provider's host: a domain (the base URL's rule), never resolved for real because
# the development transport maps it to the loopback override.
HOST = "reviewer-fake.example"
KEY = "dummy-reviewer-key-0123456789abcdef"
# Markup in the model name and in the fake's finding: both must render as text everywhere.
MODEL = "synthetic <b>model</b> & co"
MARKER = "FAKE-PROVIDER-500-MARKER-9c4d2e6b1a"
FINDING_TEXT = "Synthetic fake finding <img src=x> & </bdi>"
# Markup in one synthetic unit's text: the entity-escaped variant must render as text, and
# the raw variant must be stripped by the sanitizer (no `img`, no `onerror` attribute) —
# never an element, never executed script.
UNIT_MARKUP = '&lt;img src=x onerror="window.__synthetic_xss=true"&gt;&lt;/bdi&gt;'
UNIT_RAW_MARKUP = '<img src=x onerror="window.__synthetic_xss=true">'
GOOD_SECONDS = 2.0
SLOW_SECONDS = 30.0
STRICT_CSP = (
    "default-src 'self'; script-src 'self'; style-src 'self'; object-src 'none'; "
    "base-uri 'none'; form-action 'self'; frame-ancestors 'none'; "
    "require-trusted-types-for 'script'; trusted-types 'none'"
)
# The settings page `/admin/reviewer` is not a material page: its policy is the default one.
DEFAULT_CSP = "frame-ancestors 'none'"
VIEWPORTS = ({"width": 1280, "height": 720}, {"width": 390, "height": 844})

JOB_LINE = re.compile(
    r"Job #(\d+): <strong>(\w+)</strong>(?: — ([^<]*))? · (\d+) / (\d+) pages done\."
)
JOB_PAGE_ROW = re.compile(r"<li>PDF page (\d+) \(page #(\d+)\): (\w+)(?: — ([^<]*))?</li>")


# ---------------------------------------------------------------------------
# Synthetic bundle (pure stdlib): a three-page PDF, PNGs and the bundle JSON.


def sha256_hex(data):
    return hashlib.sha256(data).hexdigest()


def png_bytes(width, height, seed):
    """One RGB PNG, encoded with zlib only."""
    pixel = bytes([seed & 0xFF, (seed * 7 + 1) & 0xFF, 0xFF])
    raw = b"".join(b"\x00" + pixel * width for _ in range(height))

    def chunk(tag, data):
        return (
            struct.pack(">I", len(data))
            + tag
            + data
            + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)
        )

    ihdr = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", ihdr)
        + chunk(b"IDAT", zlib.compress(raw))
        + chunk(b"IEND", b"")
    )


def make_pdf(page_sizes):
    """A minimal PDF with one empty-content page per (width, height)."""
    objects = {}
    kids = []
    next_id = 3
    for width, height in page_sizes:
        page_id, content_id = next_id, next_id + 1
        next_id += 2
        objects[page_id] = (
            f"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {width} {height}] "
            f"/Contents {content_id} 0 R >>"
        ).encode()
        objects[content_id] = b"<< /Length 0 >>\nstream\n\nendstream"
        kids.append(f"{page_id} 0 R")
    objects[1] = b"<< /Type /Catalog /Pages 2 0 R >>"
    objects[2] = (
        "<< /Type /Pages /Kids [" + " ".join(kids) + f"] /Count {len(page_sizes)} >>"
    ).encode()
    out = bytearray(b"%PDF-1.5\n")
    offsets = {}
    for number in sorted(objects):
        offsets[number] = len(out)
        out += f"{number} 0 obj\n".encode() + objects[number] + b"\nendobj\n"
    start_xref = len(out)
    size = max(objects) + 1
    out += f"xref\n0 {size}\n".encode() + b"0000000000 65535 f \n"
    for number in range(1, size):
        out += f"{offsets[number]:010d} 00000 n \n".encode()
    out += (f"trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{start_xref}\n%%EOF\n").encode()
    return bytes(out)


def make_bundle(root):
    """A three-page synthetic source bundle (`reviewer-bundle/`, `reviewer-original.pdf`)."""
    bundle = root / "reviewer-bundle"
    bundle.mkdir()
    pdf = root / "reviewer-original.pdf"
    pdf.write_bytes(make_pdf([(200, 300)] * 3))
    children = []
    pages = []
    for index in range(3):
        pdf_page = index + 1
        png = png_bytes(20, 30, 40 + index)
        (bundle / f"page-{pdf_page}.png").write_bytes(png)
        page_children = []
        units = []
        for unit_index in (1, 2):
            block_id = f"/page/{index}/Text/{unit_index}"
            top = 10 + 20 * (unit_index - 1)
            polygon = [[10, top], [100, top], [100, top + 20], [10, top + 20]]
            if index == 1 and unit_index == 2:
                html = (
                    f"<p>Synthetic reviewer page {pdf_page} unit {unit_index} "
                    f"{UNIT_MARKUP} {UNIT_RAW_MARKUP}</p>"
                )
            else:
                html = f"<p>Synthetic reviewer page {pdf_page} unit {unit_index}</p>"
            page_children.append(
                {
                    "id": block_id,
                    "block_type": "Text",
                    "polygon": polygon,
                    "html": html,
                    "children": None,
                }
            )
            units.append({"id": block_id, "kind": "Text", "polygon": polygon, "html": html})
        children.append(
            {
                "id": f"/page/{index}/Page/0",
                "block_type": "Page",
                "polygon": [[0, 0], [200, 0], [200, 300], [0, 300]],
                "html": "",
                "children": page_children,
            }
        )
        pages.append(
            {
                "pdf_page": pdf_page,
                "width_points": 200,
                "height_points": 300,
                "image_sha256": sha256_hex(png),
                "units": units,
            }
        )
    raw = json.dumps({"children": children}).encode()
    (bundle / "source.json").write_bytes(raw)
    manifest = {
        "contract_version": 1,
        "source_id": "synthetic-reviewer-browser",
        "title": "Synthetic reviewer browser source",
        "system_id": "mork-borg",
        "edition": "fixture-edition",
        "language": "en",
        "source_sha256": sha256_hex(pdf.read_bytes()),
        "extraction_sha256": sha256_hex(raw),
        "extractor": {"name": "fixture", "version": "1", "settings": {}},
        "renderer": {"name": "fixture", "version": "1", "settings": {}},
        "pages": pages,
    }
    (bundle / "bundle.json").write_bytes(json.dumps(manifest).encode())
    return bundle, pdf


# ---------------------------------------------------------------------------
# The fake provider's replies (the Mistral chat wire, like the send tests' fake).


def requested_page(body):
    """The PDF page a request carries, read from the user text part's units JSON."""
    for message in body.get("messages", []):
        content = message.get("content")
        parts = content if isinstance(content, list) else [content]
        for part in parts:
            if isinstance(part, dict) and part.get("type") == "text":
                try:
                    value = json.loads(part.get("text", ""))
                except ValueError:
                    continue
                if isinstance(value, dict) and "pdf_page" in value:
                    return int(value["pdf_page"])
    return None


def findings_for(page):
    """Valid findings for `page`, citing that page's first text unit (a correction)."""
    return {
        "summary": f"Synthetic fake review of PDF page {page}.",
        "issues": [
            {
                "block_id": f"/page/{page - 1}/Text/1",
                "kind": "mis_extraction",
                "description": FINDING_TEXT,
                "suggested_correction": f"Synthetic corrected text for page {page}",
            }
        ],
        "needs_visual_review": False,
    }


def chat_reply(text, model):
    """A chat-completion reply body carrying `text` as the answer and `model` as its model."""
    return {
        "id": "chatcmpl-fake",
        "object": "chat.completion",
        "created": 0,
        "model": model,
        "choices": [
            {
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": text}],
                },
                "finish_reason": "stop",
            }
        ],
        "usage": {"prompt_tokens": 11, "completion_tokens": 7, "total_tokens": 18},
    }


def parse_job(content):
    """The job page's state, or `None` when no job exists."""
    line = JOB_LINE.search(content)
    if line is None:
        return None
    return {
        "id": int(line.group(1)),
        "state": line.group(2),
        "reason": line.group(3),
        "done": int(line.group(4)),
        "total": int(line.group(5)),
        "pages": [
            {
                "pdf_page": int(row.group(1)),
                "page_id": int(row.group(2)),
                "state": row.group(3),
                "failure": row.group(4),
            }
            for row in JOB_PAGE_ROW.finditer(content)
        ],
    }


class FakeProvider(BaseHTTPRequestHandler):
    """The Mistral chat route on HTTPS: page 1 gets a 500 with the marker, page 3 a slow
    reply, the others valid findings after a short delay."""

    key = ""
    hits = []
    bad_auth = 0

    def log_message(self, *args):
        pass

    def send_json(self, status, value):
        data = json.dumps(value).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def handle_one_request(self):
        # A cancelled job's request is dropped mid-reply by design.
        try:
            super().handle_one_request()
        except (BrokenPipeError, ConnectionResetError):
            self.close_connection = True

    def do_POST(self):  # noqa: N802 (http.server API)
        if self.path != "/v1/chat/completions":
            self.send_json(404, {"error": {"message": "no such route"}})
            return
        if self.headers.get("Authorization") != f"Bearer {FakeProvider.key}":
            FakeProvider.bad_auth += 1
            self.send_json(401, {"error": {"message": "bad key"}})
            return
        length = int(self.headers.get("Content-Length", "0"))
        body = json.loads(self.rfile.read(length))
        page = requested_page(body)
        require(page is not None, "the fake provider got no page in the request body")
        FakeProvider.hits.append(page)
        if page == 1:
            self.send_json(500, {"error": {"message": f"internal error {MARKER}"}})
            return
        if page == 3:
            time.sleep(SLOW_SECONDS)
        else:
            time.sleep(GOOD_SECONDS)
        self.send_json(200, chat_reply(json.dumps(findings_for(page)), body.get("model", MODEL)))


class FakeHTTPSServer(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self, handler, tls_context):
        super().__init__(("127.0.0.1", 0), handler)
        self.socket = tls_context.wrap_socket(self.socket, server_side=True)

    def handle_error(self, request, client_address):
        # The check's client can drop the connection mid-reply (the cancelled job's slow
        # reply): a connection reset or a TLS EOF on that socket is that disconnect, not a
        # server error. Anything else is reported as usual.
        error = sys.exc_info()[1]
        if isinstance(error, (BrokenPipeError, ConnectionResetError, ssl.SSLEOFError)):
            return
        super().handle_error(request, client_address)


# ---------------------------------------------------------------------------
# Throwaway certificates, generated at run time with the browser image's `openssl` CLI
# (/usr/bin/openssl 3.x): a CA and a leaf for `host`, RSA 2048 with SHA-256.


def openssl_certs(openssl, host, directory):
    """Generates the throwaway CA and leaf for `host` with the `openssl` CLI; returns their PEM
    texts and the leaf key's PEM."""
    ca_key = directory / "ca.key"
    ca_pem = directory / "ca.pem"
    leaf_key = directory / "leaf.key"
    leaf_csr = directory / "leaf.csr"
    leaf_pem = directory / "leaf.pem"
    extensions = directory / "leaf.ext"
    extensions.write_text(
        "basicConstraints=critical,CA:FALSE\n"
        "keyUsage=critical,digitalSignature,keyEncipherment\n"
        "extendedKeyUsage=serverAuth\n"
        "subjectKeyIdentifier=hash\n"
        "authorityKeyIdentifier=keyid,issuer\n"
        f"subjectAltName=DNS:{host}\n"
    )

    def run(*command):
        result = subprocess.run([openssl, *command], capture_output=True, timeout=60, check=False)
        require(result.returncode == 0, f"openssl failed: {command} {result.stderr!r}")

    run(
        "req",
        "-x509",
        "-newkey",
        "rsa:2048",
        "-nodes",
        "-keyout",
        str(ca_key),
        "-out",
        str(ca_pem),
        "-days",
        "2",
        "-subj",
        "/CN=Mimik browser check throwaway CA",
        "-addext",
        "basicConstraints=critical,CA:TRUE",
        "-addext",
        "keyUsage=critical,keyCertSign,cRLSign",
        "-addext",
        "subjectKeyIdentifier=hash",
    )
    run(
        "req",
        "-newkey",
        "rsa:2048",
        "-nodes",
        "-keyout",
        str(leaf_key),
        "-out",
        str(leaf_csr),
        "-subj",
        f"/CN={host}",
    )
    run(
        "x509",
        "-req",
        "-in",
        str(leaf_csr),
        "-CA",
        str(ca_pem),
        "-CAkey",
        str(ca_key),
        "-CAcreateserial",
        "-out",
        str(leaf_pem),
        "-days",
        "2",
        "-extfile",
        str(extensions),
    )
    return ca_pem.read_text(), leaf_pem.read_text(), leaf_key.read_text()


def generate_certs(host, directory):
    """Generates the throwaway CA and leaf into `directory` with the `openssl` CLI and returns
    their paths; fails clearly when the image has no openssl."""
    openssl = shutil.which("openssl")
    require(
        openssl is not None,
        "openssl is missing: the browser image's /usr/bin/openssl generates the throwaway"
        " certificates",
    )
    ca_pem, leaf_pem, leaf_key = openssl_certs(openssl, host, directory)
    ca_path = directory / "ca.pem"
    leaf_path = directory / "leaf.pem"
    key_path = directory / "leaf.key"
    ca_path.write_text(ca_pem)
    leaf_path.write_text(leaf_pem)
    key_path.write_text(leaf_key)
    return ca_path, leaf_path, key_path


# ---------------------------------------------------------------------------
# The browser scenario.


def rows(directory, sql, parameters=()):
    path = directory / "smoke.sqlite3"
    with sqlite3.connect(f"{path.as_uri()}?mode=ro", uri=True) as db:
        return db.execute(sql, parameters).fetchall()


def page_content(page):
    """`page.content()` with one retry: the job page's 2 s meta refresh can fire mid-read and
    Playwright then reports a navigation error."""
    from playwright.sync_api import Error, TimeoutError

    try:
        return page.content()
    except (Error, TimeoutError):
        page.wait_for_timeout(200)
        return page.content()


class Checks:
    """Every visited document: strict CSP on material pages and the settings page's own
    policy, no console or script failure (a busy region crop's console error only when a crop
    really answered 503), no overflow, and neither the key nor the marker in any page."""

    def __init__(self, context, javascript):
        self.context = context
        self.javascript = javascript
        self.consoles = []
        self.errors = []
        self.seen = []
        self.last_content = ""
        self.crops = BusyCrops(javascript)
        # Every main-frame navigation of the scenario's page, with its time: the no-JS reload
        # check tells the Reload click's own navigation from the meta refresh that follows it.
        self.navigations = []
        self.refresh_waited = False  # no-JS: a meta refresh's own navigation was waited on
        self.reloaded = False  # no-JS: the Reload link was clicked on a running job

    def page(self):
        page = self.context.new_page()
        page.add_init_script("window.__synthetic_xss = false")
        if self.javascript:
            page.add_init_script(CSP_PROBE)

        def navigated(frame):
            if frame == page.main_frame:
                self.navigations.append((frame.url, time.monotonic()))

        page.on("framenavigated", navigated)
        page.on(
            "console",
            lambda message: self.consoles.append(
                (message.type, message.text, message.location.get("url", ""), page)
            ),
        )
        page.on("pageerror", lambda error: self.errors.append(str(error)))
        self.crops.watch(page, self.consoles)
        return page

    def clean(self, page, label):
        if self.javascript:
            # A crop that answered 503 and was retried to success by the page script must
            # not fail the run: settle the crops and record the loaded paths.
            self.crops.note_recovered(crops_settled(page))
        no_overflow(page, f"API reviewer {label}")
        content = page_content(page)
        self.last_content = content
        self.seen.append(content)
        for secret in (KEY, MARKER):
            require(secret not in content, f"{secret} appeared in a page ({label})")
        if self.javascript:
            require(
                page.evaluate("window.__csp") == [],
                f"CSP violations on {label}: {page.evaluate('window.__csp')}",
            )
        else:
            require(
                not any(
                    "Content Security Policy" in text or "Trusted Type" in text
                    for _, text, _, _ in self.consoles
                ),
                f"no-JS CSP failure on {label}: {self.consoles}",
            )
        left = [
            (text, url)
            for index, (kind, text, url, _) in enumerate(self.consoles)
            if kind == "error" and not self.crops.accepts(index, kind, text, url)
        ]
        require(not left, f"console errors on {label}: {left}")
        require(not self.errors, f"script errors on {label}: {self.errors}")

    def goto(self, page, path):
        response = page.goto(urljoin(ORIGIN, path), wait_until="load")
        require(
            response is not None and response.status == 200,
            f"GET {path}: {response.status if response else 'no response'}",
        )
        page_path = urlsplit(response.url).path
        if page_path.startswith("/admin/materials"):
            require(
                response.headers.get("content-security-policy") == STRICT_CSP,
                f"GET {path} lost its strict CSP",
            )
        elif page_path == "/admin/reviewer":
            require(
                response.headers.get("content-security-policy") == DEFAULT_CSP,
                f"GET {path} lost its CSP",
            )
        self.clean(page, path)

    def submit(self, page, form, button=None, status=303):
        action = urljoin(ORIGIN, form.get_attribute("action"))
        with page.expect_navigation(wait_until="load"):
            with page.expect_response(
                lambda response: response.url == action and response.request.method == "POST"
            ) as info:
                (button if button is not None else form.locator("button")).click()
        require(
            info.value.status == status,
            f"POST {action}: expected {status}, got {info.value.status}",
        )
        self.clean(page, action)


def login(checks, page, password):
    checks.goto(page, "/auth/login")
    page.locator('[name="login"]').fill(OWNER)
    page.locator('[name="password"]').fill(password.decode())
    with page.expect_navigation(wait_until="load"):
        page.locator('form[action="/auth/login"] button').click()
    require(urlsplit(page.url).path != "/auth/login", "login did not redirect")
    checks.clean(page, "after login")


def settings(checks, page, base_url):
    """Stores the dummy key and the model through the settings page. The page's readiness
    check is local validation (a set key, a model, a valid base URL — it contacts nothing, so
    it passes without the fake) and must show as ready."""
    checks.goto(page, "/admin/reviewer")
    key_form = page.locator('form[action="/admin/reviewer/key"]')
    key_form.locator('[name="key"]').fill(KEY)
    checks.submit(page, key_form)
    require("Set the API key" in page_content(page), "the key was not stored")
    checks.goto(page, "/admin/reviewer")
    form = page.locator('form[action="/admin/reviewer/settings"]')
    form.locator('input[name="provider"][value="mistral"]').check()
    form.locator('[name="base_url"]').fill(base_url)
    form.locator('[name="model"]').fill(MODEL)
    checks.submit(page, form)
    require(
        "a reviewer can be built" in page.locator("body").inner_text(),
        "the readiness check did not pass with the stored base URL, key and model",
    )


def preview(checks, page, source, page_ids, keep, base_url):
    """Drives the selection form to `keep` (PDF pages) with the confirmation ticked; the
    preview must not be built before the tick. Returns the selected (page id, pdf page)s."""
    checks.goto(page, f"/admin/materials/sources/{source}/reviewer")
    content = page_content(page)
    require(
        "No exclusion is recorded for this source" in content,
        "the no-exclusion statement is missing",
    )
    require(
        "What would be sent" not in content,
        "the preview was built without the no-exclusion confirmation",
    )
    form = page.locator(f'form[action="/admin/materials/sources/{source}/reviewer"]')
    form.locator('input[name="confirmed"]').check()
    for page_id, pdf_page in page_ids:
        box = form.locator(f'input[name="page"][value="{page_id}"]')
        if pdf_page in keep:
            box.check()
        else:
            box.uncheck()
    with page.expect_navigation(wait_until="load"):
        form.locator("button").click()
    checks.clean(page, "preview")
    require(
        "What would be sent" in page_content(page),
        "the preview was not built after the confirmation was ticked",
    )
    selected = [(page_id, pdf_page) for page_id, pdf_page in page_ids if pdf_page in keep]
    header = page.locator("section.panel").first.inner_text()
    require(
        f"{len(selected)} page(s)" in header,
        f"the header's page count differs: {header}",
    )
    require(base_url.startswith(f"https://{HOST}:"), f"the header's endpoint differs: {header}")
    require(base_url in header, f"the header's endpoint differs: {header}")
    require(MODEL in header, f"the model name is not in the header as text: {header}")
    require(
        page.locator("section.panel b").count() == 0,
        "the model name became markup in the header",
    )
    for page_id, pdf_page in selected:
        image_href = page.locator(f'a[href$="/reviewer/pages/{page_id}/image"]')
        units_href = page.locator(f'a[href$="/reviewer/pages/{page_id}/units"]')
        require(image_href.count() == 1 and units_href.count() == 1, "a page link is missing")
        image = checks.context.request.get(urljoin(ORIGIN, image_href.get_attribute("href")))
        require(
            image.status == 200
            and image.headers.get("content-type") == "image/png"
            and image.headers.get("cache-control") == "no-store",
            f"the image link of page {pdf_page} differs: {image.status} {image.headers}",
        )
        require(image.body()[:8] == b"\x89PNG\r\n\x1a\n", "the image link is not a PNG")
        units = checks.context.request.get(urljoin(ORIGIN, units_href.get_attribute("href")))
        require(
            units.status == 200
            and units.headers.get("content-type") == "application/json"
            and units.headers.get("cache-control") == "no-store",
            f"the unit JSON link of page {pdf_page} differs: {units.status} {units.headers}",
        )
        value = json.loads(units.body())
        require(
            value.get("pdf_page") == pdf_page and "extracted_page" in value,
            f"the unit JSON of page {pdf_page} is not the sent payload",
        )
        # Neither the key nor the marker may reach the fetched image or unit JSON.
        for fetched in (image, units):
            body = fetched.body()
            require(
                KEY.encode() not in body and MARKER.encode() not in body,
                f"the key or the marker reached the response of {fetched.url}",
            )
    return selected


def send(checks, page, source):
    """Posts the Send form (with the required confirmation checkbox) and lands on the job
    page."""
    form = page.locator(f'form[action="/admin/materials/sources/{source}/reviewer/send"]')
    form.locator('input[name="confirm"]').check()
    checks.submit(page, form)
    require(
        "/reviewer/job" in urlsplit(page.url).path,
        f"the send did not reach the job page: {page.url}",
    )


def job_state(checks, page, source):
    """One poll of the job page; each poll is the page's own reload."""
    checks.goto(page, f"/admin/materials/sources/{source}/reviewer/job")
    return parse_job(checks.last_content)


def wait_own_navigation(checks, page, before, label):
    """Waits for the job page's own navigation — the 2 s meta refresh, with no goto of ours —
    and requires the job to have advanced: more pages done, or a new state. Without JavaScript
    this is the only proof that progress advances on its own."""
    from playwright.sync_api import Error, TimeoutError

    for _ in range(2):
        try:
            with page.expect_navigation(wait_until="load", timeout=5000):
                pass
        except (Error, TimeoutError):
            break  # no own navigation within 5 s; the state read below decides
        after = parse_job(page_content(page))
        checks.clean(page, f"job {label}")
        if after is not None and (
            after["done"] > before["done"] or after["state"] != before["state"]
        ):
            return after
    after = parse_job(page_content(page))
    require(
        after is not None and (after["done"] > before["done"] or after["state"] != before["state"]),
        f"the {label} never advanced the job: {before} -> {after}",
    )
    return after


def reload_running_job(checks, page, source):
    """Clicks the job page's Reload link while the job is surely running, then waits for a
    real refresh of the still-running page. The click's own navigation lands immediately; the
    meta refresh of the reloaded page fires two seconds after it, so only a navigation that
    late is the refresh, never the click. JavaScript off only."""
    state = job_state(checks, page, source)
    require(
        state is not None and state["state"] == "running",
        f"the job is not running, the Reload link cannot be exercised: {state}",
    )
    require("Reload</a>" in checks.last_content, "a running job page carries no reload link")
    clicked_at = time.monotonic()
    with page.expect_navigation(wait_until="load"):
        page.get_by_role("link", name="Reload", exact=True).click()
    checks.clean(page, "job reload")
    checks.reloaded = True
    reloaded = parse_job(checks.last_content)
    require(
        reloaded is not None and reloaded["state"] == "running",
        f"the Reload click did not land on a running job page: {reloaded}",
    )
    # A real refresh of the still-running page, not the click's own navigation: the meta
    # refresh of the reloaded page fires two seconds after the click, never this early.
    not_before = clicked_at + 1.5
    deadline = time.monotonic() + 10.0
    while not any(moment >= not_before for _, moment in checks.navigations):
        require(
            time.monotonic() < deadline,
            "no real refresh of the still-running page followed the Reload click",
        )
        page.wait_for_timeout(100)
    page.wait_for_load_state("load")
    after = parse_job(page_content(page))
    checks.clean(page, "job refresh after the reload")
    require(
        after is not None and after["state"] == "running",
        f"the refresh after the Reload click did not reload the still-running page: {after}",
    )
    return after


def wait_job(checks, page, source, timeout=40.0):
    """Polls the job page until the job ends. With JavaScript off, the first running poll also
    waits for the meta refresh's own navigation (which must advance the job). Returns (final,
    saw_running, saw_progress)."""
    deadline = time.monotonic() + timeout
    saw_running = False
    saw_progress = False
    while True:
        state = job_state(checks, page, source)
        if state is None:
            return None, saw_running, saw_progress
        if state["state"] != "running":
            return state, saw_running, saw_progress
        saw_running = True
        if state["done"] > 0:
            saw_progress = True
        require(
            '<meta http-equiv="refresh" content="2">' in checks.last_content,
            "a running job page carries no meta refresh",
        )
        require("Reload</a>" in checks.last_content, "a running job page carries no reload link")
        if not checks.javascript and not checks.refresh_waited:
            checks.refresh_waited = True
            state = wait_own_navigation(checks, page, state, "meta refresh")
            continue
        if time.monotonic() > deadline:
            raise AssertionError("the review job did not finish in time")
        time.sleep(1.0)


def wait_progress(checks, page, source, done, timeout=30.0):
    """Waits until the running job reports `done` pages done (progress advances)."""
    deadline = time.monotonic() + timeout
    while True:
        state = job_state(checks, page, source)
        require(state is not None and state["state"] == "running", f"the job ended early: {state}")
        if state["done"] >= done:
            return state
        require(time.monotonic() < deadline, f"progress never reached {done}: {state}")
        time.sleep(0.5)


def job_button(checks, page, source, action, name):
    """Posts one of the job page's forms. The job page's 2 s meta refresh can fire during the
    click and steal the navigation `submit` waits for, so when the page still refreshes
    itself it is re-navigated with a bare `page.goto` and the click follows at once; the
    document checks run after the POST landed (`submit` cleans)."""
    path = f"/admin/materials/sources/{source}/reviewer/job"
    form = page.locator(f'form[action="{path}/{action}"]')
    require(form.count() == 1, f"the {name} form is missing")
    if '<meta http-equiv="refresh"' in page_content(page):
        response = page.goto(urljoin(ORIGIN, path), wait_until="load")
        require(
            response is not None and response.status == 200,
            f"GET {path}: {response.status if response else 'no response'}",
        )
        require(
            response.headers.get("content-security-policy") == STRICT_CSP,
            "the re-navigated job page lost its strict CSP",
        )
        form = page.locator(f'form[action="{path}/{action}"]')
        require(form.count() == 1, f"the {name} form is missing after the re-navigation")
    checks.submit(page, form, form.get_by_role("button", name=name, exact=True))


def run_scenario(context, directory, source, page_ids, base_url, password, javascript):
    checks = Checks(context, javascript)
    page = checks.page()
    login(checks, page, password)

    # 1. Settings: the key and the model through the page; the local readiness check passes.
    settings(checks, page, base_url)

    # 2. Preview: the confirmation is required; then the header and the per-page links.
    preview(checks, page, source, page_ids, keep={1, 2}, base_url=base_url)

    # 3. Send: progress, refresh, and the failed page's fixed message only.
    FakeProvider.hits.clear()
    send(checks, page, source)
    final, saw_running, _ = wait_job(checks, page, source)
    require(final is not None and final["state"] == "succeeded", f"job A ended as {final}")
    require(saw_running, "job A never showed as running")
    by_page = {row["pdf_page"]: row for row in final["pages"]}
    require(
        by_page[1]["state"] == "failed"
        and by_page[1]["failure"] == "the provider failed (HTTP 5xx)",
        f"the failed page does not show only the fixed message: {by_page[1]}",
    )
    require(by_page[2]["state"] == "succeeded", f"page 2 did not succeed: {by_page[2]}")
    require(sorted(FakeProvider.hits) == [1, 2], f"the fake saw {FakeProvider.hits}")
    require(MARKER not in page_content(page), "the marker appeared on the job page")

    # 4. Save: the notice on the review screen and the report's suggestions in it.
    job_button(checks, page, source, "save", "Save the report to the review screen")
    require("/review?report=" in page.url, f"the save did not redirect to the review: {page.url}")
    notice = page.locator('p[role="status"]').first.inner_text()
    require(
        "The API review stored suggestion report #" in notice,
        f"the save notice differs: {notice}",
    )
    require(
        rows(directory, "SELECT count(*) FROM source_review_jobs") == [(0,)],
        "the save left job rows behind",
    )
    reports = rows(
        directory,
        "SELECT id, correction, note FROM source_suggestion_reports WHERE source_id=?",
        (source,),
    )
    require(
        len(reports) == 1 and reports[0][1] == 1,
        f"the saved report differs: {reports}",
    )
    good_page = next(page_id for page_id, pdf_page in page_ids if pdf_page == 2)
    checks.goto(page, f"/admin/materials/pages/{good_page}")
    cards = page.locator("[data-suggestion]")
    require(cards.count() >= 1, "no suggestion card on the review screen")
    card = cards.first
    text = card.inner_text()
    require(FINDING_TEXT in text, f"the finding is not shown as text: {text}")
    require(f"reviewer:{MODEL}" in text, f"the origin is not shown: {text}")
    require(card.locator("img").count() == 0, "the finding text became markup")
    # One synthetic unit's text carries markup: the escaped variant renders as text, and the
    # raw variant is stripped by the sanitizer (no `img`, no event-handler attribute).
    extract = page.locator(".source-extract", has_text="<img src=x onerror=").first
    require(extract.count() == 1, "the markup-bearing unit text is not shown as text")
    require("&lt;img src=x onerror=" in page_content(page), "the unit's markup is not escaped")
    require(extract.locator("img").count() == 0, "the unit's raw markup became an element")
    require(
        extract.evaluate(
            "el => ![...el.querySelectorAll('*')].some(x =>"
            " [...x.attributes].some(a => a.name.toLowerCase().startsWith('on')))"
        ),
        "the unit's raw markup left an event-handler attribute",
    )
    if checks.javascript:
        require(
            page.evaluate("window.__synthetic_xss") is False,
            "the unit's raw markup executed",
        )

    # 5. Discard, then a second send cancelled during the slow reply.
    preview(checks, page, source, page_ids, keep={1}, base_url=base_url)
    FakeProvider.hits.clear()
    send(checks, page, source)
    final, _, _ = wait_job(checks, page, source)
    require(final is not None and final["pages"][0]["state"] == "failed", f"job B: {final}")
    require(sorted(FakeProvider.hits) == [1], f"the fake saw {FakeProvider.hits}")
    job_button(checks, page, source, "discard", "Discard the job")
    require(
        "No review job exists" in checks.last_content,
        "the discard did not clear the job",
    )
    require(
        rows(directory, "SELECT count(*) FROM source_review_jobs") == [(0,)],
        "the discard left job rows behind",
    )

    preview(checks, page, source, page_ids, keep={2, 3}, base_url=base_url)
    FakeProvider.hits.clear()
    send(checks, page, source)
    # wait_progress is the progress evidence: it returns only once the running job reports
    # `done` pages, so the cancel below happens while progress has advanced.
    progress = wait_progress(checks, page, source, done=1)
    require(
        progress["state"] == "running" and progress["done"] >= 1,
        f"progress never advanced on the second send: {progress}",
    )
    if not checks.javascript:
        # The Reload link, exercised while the job is surely running (page 3's slow reply is
        # still pending); a real refresh of the still-running page must follow the click.
        reload_running_job(checks, page, source)
    job_button(checks, page, source, "cancel", "Cancel the job")
    final, _, _ = wait_job(checks, page, source)
    require(final is not None and final["state"] == "cancelled", f"job C ended as {final}")
    by_page = {row["pdf_page"]: row for row in final["pages"]}
    require(
        by_page[2]["state"] == "succeeded" and by_page[3]["state"] == "cancelled",
        f"the cancelled job's pages differ: {by_page}",
    )
    if not checks.javascript:
        require(checks.refresh_waited, "the no-JS meta-refresh wait never ran")
        require(checks.reloaded, "the no-JS Reload click never ran")
    job_button(checks, page, source, "save", "Save the report to the review screen")
    require("/review?report=" in page.url, f"the second save did not redirect: {page.url}")
    reports = rows(
        directory,
        "SELECT id, correction FROM source_suggestion_reports WHERE source_id=? ORDER BY id",
        (source,),
    )
    require(
        len(reports) == 2 and all(row[1] == 1 for row in reports),
        f"save did not keep the succeeded pages: {reports}",
    )
    # Everything seen so far: neither the key nor the marker anywhere.
    for content in checks.seen:
        require(KEY not in content and MARKER not in content, "the key or the marker leaked")


def prepare(binary, directory, fixture):
    registry_cli(
        binary,
        directory,
        "register-ruleset",
        "--game-id",
        "mork-borg",
        "--game-label",
        "MÖRK BORG",
        "--edition-id",
        "fixture",
        "--edition-label",
        "Synthetic edition",
    )
    registry_cli(
        binary,
        directory,
        "register-ruleset-alias",
        "--game-id",
        "mork-borg",
        "--edition-id",
        "fixture",
        "--legacy-edition",
        "fixture-edition",
    )
    registry_cli(
        binary,
        directory,
        "import-source",
        "--bundle",
        str(fixture / "bundle"),
        "--pdf",
        str(fixture / "original.pdf"),
    )
    bundle, pdf = make_bundle(directory)
    registry_cli(binary, directory, "import-source", "--bundle", str(bundle), "--pdf", str(pdf))
    found = rows(
        directory,
        "SELECT s.id, p.id, p.pdf_page FROM sources s JOIN source_pages p ON p.source_id=s.id "
        "WHERE s.source_id='synthetic-reviewer-browser' ORDER BY p.pdf_page",
    )
    require(len(found) == 3, f"the synthetic reviewer source has {len(found)} pages")
    return found[0][0], [(row[1], row[2]) for row in found]


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("binary", type=Path, help="A development (dev-endpoint) mimik build")
    parser.add_argument("--fixture", type=Path, required=True, help="source_fixture output")
    args = parser.parse_args(argv)
    binary, fixture = args.binary.resolve(strict=True), args.fixture.resolve(strict=True)
    from playwright.sync_api import sync_playwright

    with tempfile.TemporaryDirectory(prefix="mimik-reviewer-certs-") as cert_dir:
        ca_path, leaf_path, key_path = generate_certs(HOST, Path(cert_dir))
        tls = ssl_context(leaf_path, key_path)
        server = FakeHTTPSServer(FakeProvider, tls)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        port = server.server_address[1]
        base_url = f"https://{HOST}:{port}/"
        FakeProvider.key = KEY
        with sync_playwright() as playwright:
            browser = playwright.chromium.launch(args=["--disable-background-networking"])
            try:
                for viewport in VIEWPORTS:
                    for javascript in (True, False):
                        with tempfile.TemporaryDirectory(prefix="mimik-reviewer-browser-") as temp:
                            directory = fresh_directory(Path(temp) / "data")
                            passwords = demo_passwords()
                            create_accounts(binary, directory, passwords)
                            source, page_ids = prepare(binary, directory, fixture)
                            FakeProvider.hits.clear()
                            FakeProvider.bad_auth = 0
                            extra = (
                                "--reviewer-dev-resolve",
                                f"{HOST}=127.0.0.1:{port}",
                                "--reviewer-dev-ca",
                                str(ca_path),
                            )
                            process, log = start(binary, directory, auth=True, extra=extra)
                            try:
                                context = browser.new_context(
                                    viewport=viewport, java_script_enabled=javascript
                                )
                                try:
                                    run_scenario(
                                        context,
                                        directory,
                                        source,
                                        page_ids,
                                        base_url,
                                        passwords[OWNER],
                                        javascript,
                                    )
                                finally:
                                    context.close()
                            finally:
                                stop(process, log)
                            log_text = (directory / "server.log").read_text()
                            require(
                                KEY not in log_text and MARKER not in log_text,
                                "the key or the marker reached the server log",
                            )
                            require(
                                FakeProvider.bad_auth == 0,
                                "the fake provider saw a request without the key",
                            )
                        print(
                            f"API reviewer passed: {viewport['width']} px, JavaScript={javascript}"
                        )
            finally:
                browser.close()
        server.shutdown()
    print("API reviewer Chromium scenario passed (development build, fake HTTPS provider).")
    return 0


def ssl_context(leaf_path, key_path):
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(str(leaf_path), str(key_path))
    context.set_alpn_protocols(["http/1.1"])
    return context


if __name__ == "__main__":
    raise SystemExit(main())
