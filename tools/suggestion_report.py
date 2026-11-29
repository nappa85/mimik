"""Report helpers shared by the Python suggestion producers: the closed emitted v2 findings
subset and the whole-report importer bounds, plus the report writer."""

import json
from functools import lru_cache
from pathlib import Path

from source_bundle import write_json


@lru_cache(maxsize=1)
def findings_validator():
    try:
        from jsonschema import Draft202012Validator
    except ImportError:
        return None
    schema = json.loads(
        (Path(__file__).resolve().parents[1] / "schemas" / "suggestion-report.v2.json").read_text()
    )
    return Draft202012Validator({"$ref": "#/$defs/findings", "$defs": schema["$defs"]})


def validate_report_findings(findings, *, actions=True):
    """Closed emitted subset of suggestion-report.v2 plus Rust importer bounds.

    The one remaining producer (`tools/crosscheck_text_layer.py`) emits only
    correction/note unit or page findings. Keep this dependency-free for the pdftext
    runtime; other v2 actions are not generated here.
    """
    if (
        not isinstance(findings, dict)
        or set(findings) != {"summary", "issues", "needs_visual_review"}
        or not isinstance(findings["summary"], str)
        or not isinstance(findings["needs_visual_review"], bool)
        or not isinstance(findings["issues"], list)
    ):
        raise ValueError("findings must match the closed report schema")
    if len(findings["issues"]) > 5000:
        raise ValueError("issues exceeds the 5,000 issue limit")
    keys = {"block_id", "kind", "description", "suggested_correction"}
    if actions:
        keys = keys | {"action"}
    for index, issue in enumerate(findings["issues"], 1):
        if not isinstance(issue, dict) or set(issue) != keys:
            raise ValueError(f"issue {index}: fields must match the closed report schema")
        for field, limit, nullable in (
            ("description", 5000, False),
            ("suggested_correction", 20000, True),
            ("block_id", 512, True),
        ):
            value = issue[field]
            if nullable and value is None:
                continue
            if not isinstance(value, str):
                raise ValueError(f"issue {index}: {field} must be text")
            size = len(value.encode("utf-8")) if field == "block_id" else len(value)
            if size > limit or "\0" in value or (field == "description" and not value.strip()):
                raise ValueError(
                    f"issue {index}: {field} must be nonblank where required, NUL-free and at most {limit} {'bytes' if field == 'block_id' else 'characters'}"
                )
        if not isinstance(issue["kind"], str):
            raise ValueError(f"issue {index}: kind must be text")
        if actions:
            if issue["action"] not in ("correction", "note"):
                raise ValueError(f"issue {index}: action is not emitted by crosscheck_text_layer")
            if issue["action"] == "correction" and (
                issue["block_id"] is None or not (issue["suggested_correction"] or "").strip()
            ):
                raise ValueError(
                    f"issue {index}: correction needs block_id and nonblank suggested_correction"
                )
    if actions and (validator := findings_validator()) is not None:
        error = next(validator.iter_errors(findings), None)
        if error is not None:
            location = ".".join(str(part) for part in error.absolute_path)
            raise ValueError(
                f"findings.{location}: violates suggestion-report.v2 schema ({error.validator})"
            )
    return findings


def validate_report_append(report, record):
    """Apply whole-report importer limits before accepting a successful page."""
    for field, expected in (("returned_model", str), ("usage", dict)):
        if record.get(field) is not None and not isinstance(record[field], expected):
            raise ValueError(f"{field} has the wrong type for suggestion-report.v2")
    pages = report["pages"] + [record]
    if sum(len(page.get("findings", {}).get("issues", [])) for page in pages) > 5000:
        raise ValueError("issues exceeds the report's 5,000 issue limit")
    candidate = dict(report, pages=pages)
    if (
        len((json.dumps(candidate, ensure_ascii=False, indent=2) + "\n").encode("utf-8"))
        > 4 * 1024 * 1024
    ):
        raise ValueError(
            "Page would exceed the report's 4 MiB file limit; review fewer pages or shorter findings."
        )


def validate_report_origin(prefix, name):
    """Match the importer's UTF-8 byte and Unicode control-character limits."""
    origin = f"{prefix}:{name}"
    if len(origin.encode("utf-8")) > 100 or any(
        ord(char) < 32 or 127 <= ord(char) <= 159 for char in origin
    ):
        raise ValueError("Report origin must be at most 100 UTF-8 bytes and control-free.")


def write_report(path, report):
    # A failed-page record also consumes space: never overwrite the last valid
    # report if even the failure metadata would exceed the importer's file cap.
    if (
        len((json.dumps(report, ensure_ascii=False, indent=2) + "\n").encode("utf-8"))
        > 4 * 1024 * 1024
    ):
        raise ValueError("Report exceeds the 4 MiB file limit; review fewer pages.")
    write_json(path, report)
