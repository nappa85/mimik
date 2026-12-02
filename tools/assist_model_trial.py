"""Live trial of a second model through `/admin/assistant` (ASSIST-L47; prototype tooling,
reported as live inference).

A release build starts the runtime on the GPU path with its default model; the player runs one
job on it. The Owner then tries the second model ("Try", which hashes, starts, primes,
calibrates and sends Mimik's five synthetic phrases), reads the trial report, switches to it,
and the player runs the live smoke's jobs on it (a first job, a second from the prompt cache, a
job superseded mid-generation, then one that must finish in its usual time); the Owner then
switches back. Synthetic phrases only. Prints one JSON object.

It refuses to start, and kills the server, outside the GPU window, with the fan not manual at
pwm >= 230, or at the junction limit (`assist_runtime_measure.gpu_refusal`, the GPU live
tool's thermal guard), checked every second.

  python3 tools/assist_model_trial.py <release mimik> --fixture <dir> --models-dir <0700 dir> \
      --runtime <llama dir> --trial-model <file in models dir> --data <new dir>
"""

import argparse
import html
import json
import re
import sys
import threading
import time
from pathlib import Path

import assist_gpu_live
import toolloop_ops as ops
from assist_demo import (
    OWNER,
    PLAYER,
    create_accounts,
    create_sheet,
    demo_passwords,
    fresh_directory,
)
from assist_live_smoke import post_json, scribble, start_job, unit_csrf, wait
from assist_runtime_measure import gpu_refusal
from smoke_release import (
    FormFields,
    auth_cookie,
    auth_fields,
    auth_login,
    auth_request,
    prepare_unknown_registry_source,
    publish_assist_definition,
    require,
    start,
    stop,
)

HWMON = Path("/sys/class/hwmon")


def sign_in(login, password):
    response = auth_request("/auth/login")
    return auth_login(auth_cookie(response), auth_fields(response, "/auth/login"), login, password)


def thermal_watch(process, stopped):
    """Kills the server once the GPU run must stop (schedule, fan, junction)."""
    guard = ops.ThermalGuard(assist_gpu_live.LIMITS)

    def run():
        while not stopped.is_set():
            now = time.time()
            why = gpu_refusal(HWMON, now)
            if why is None:
                kind, reason = guard.check(ops.read_sensors(HWMON), now, ops.read_fan(HWMON))
                why = f"{kind}: {reason}" if kind else None
            if why:
                print(f"STOPPED: {why}", file=sys.stderr, flush=True)
                process.kill()
                return
            time.sleep(1)

    threading.Thread(target=run, daemon=True).start()


def admin_form(cookie, action):
    """The fields of the form posting to `action` on `/admin/assistant`, or None."""
    page = auth_request("/admin/assistant", cookie=cookie)[2]
    parser = FormFields()
    parser.feed(page)
    return (dict(parser.forms[action]) if action in parser.forms else None), page


def page_text(page):
    main = page.split("<main", 1)[-1]
    return re.sub(r"\s+", " ", html.unescape(re.sub(r"<[^>]+>", " ", main))).strip()


def owner_post(cookie, action, **fields):
    form, _ = admin_form(cookie, action)
    require(form is not None, f"no form {action} on /admin/assistant")
    status, _, body = auth_request(action, cookie=cookie, form=dict(form, **fields))
    require(status in (200, 303), f"{action} answered {status}: {page_text(body)[:300]}")


def generation(cookie):
    found = re.search(r"Generation (\d+)", page_text(admin_form(cookie, "")[1]))
    return int(found[1]) if found else 0


def changed(cookie, action, **fields):
    """Posts a model change and waits until the manager has acted on it (a newer generation on
    the page): a job admitted before that runs on the old session, which the change ends
    ("the assistant restarted: ask again", by design)."""
    before = generation(cookie)
    owner_post(cookie, action, **fields)
    began = time.monotonic()
    while generation(cookie) <= before:
        require(time.monotonic() - began < 300, f"{action} never took effect")
        time.sleep(1)


def until_ready(cookie, sheet, phrase, limit=1800):
    """Starts a job once the runtime answers (503 "starting" until then); its poll path."""
    began = time.monotonic()
    csrf, key = scribble(cookie, sheet, phrase)
    while True:
        status, _, body = post_json(f"{sheet}/interpretations", cookie, {"csrf": csrf, "note": key})
        if status in (200, 202):
            return json.loads(body)["poll"], time.monotonic() - began
        require(status == 503, f"start answered {status}: {body[:200]}")
        require(time.monotonic() - began < limit, "the assistant never became ready")
        time.sleep(2)


def summary(answer, seconds):
    out = {"seconds": round(seconds, 2), "state": answer["state"]}
    if answer["state"] == "options":
        out["options"] = [option["expression"] for option in answer["options"]]
    return out


def jobs(cookie, sheet):
    """The live smoke's jobs on the active model."""
    out = {}
    # Not the default model's phrase: the same note would reuse that answer.
    poll, ready = until_ready(cookie, sheet, "took 16 damage")
    out["ready_after_seconds"] = round(ready, 1)
    out["first"] = summary(*wait(cookie, poll))
    if out["first"]["state"] == "options":
        csrf, _ = unit_csrf(cookie, sheet)
        answer, _ = wait(cookie, poll, limit=5)
        status, _, _ = post_json(answer["options"][0]["action"], cookie, {"csrf": csrf})
        out["first"]["apply_status"] = status
    csrf, key = scribble(cookie, sheet, "healed 4")
    out["second"] = summary(*wait(cookie, start_job(cookie, sheet, csrf, key)))
    csrf, key = scribble(cookie, sheet, "lost a third of it, rounded down, after the fall")
    first_poll = start_job(cookie, sheet, csrf, key)
    time.sleep(20)
    csrf, key = scribble(cookie, sheet, "took 3 damage")
    out["after_cancel"] = summary(*wait(cookie, start_job(cookie, sheet, csrf, key)))
    out["after_cancel"]["superseded"] = wait(cookie, first_poll, limit=5)[0]["state"]
    return out


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("binary", type=Path)
    parser.add_argument("--fixture", type=Path, required=True)
    parser.add_argument("--models-dir", type=Path, required=True)
    parser.add_argument("--runtime", type=Path, required=True)
    parser.add_argument("--trial-model", required=True, help="a file name in --models-dir")
    parser.add_argument("--data", type=Path, required=True)
    args = parser.parse_args(argv)
    why = gpu_refusal(HWMON)
    require(why is None, f"refused: {why}")
    binary = args.binary.resolve(strict=True)
    fixture = args.fixture.resolve(strict=True)
    models = args.models_dir.resolve(strict=True)
    require((models / args.trial_model).is_file(), "the trial model is not in --models-dir")
    directory = fresh_directory(args.data)
    passwords = demo_passwords()
    create_accounts(binary, directory, passwords)
    prepare_unknown_registry_source(binary, directory, fixture)
    version = publish_assist_definition(binary, directory, fixture)
    extra = (
        "--assistant",
        "--models-dir",
        str(models),
        "--assistant-runtime",
        str(args.runtime.resolve(strict=True)),
    )
    process, log = start(binary, directory, auth=True, extra=extra)
    stopped = threading.Event()
    thermal_watch(process, stopped)
    out = {"trial_model": args.trial_model}
    try:
        sheet = create_sheet(passwords[PLAYER], version)
        player = sign_in(PLAYER, passwords[PLAYER])
        owner = sign_in(OWNER, passwords[OWNER])
        poll, ready = until_ready(player, sheet, "took 15 damage")
        out["default"] = {"ready_after_seconds": round(ready, 1), **summary(*wait(player, poll))}

        # The trial: Try, then wait for its report (a Switch form when it passed).
        began = time.monotonic()
        owner_post(owner, "/admin/assistant/model/try", model=f"local:{args.trial_model}")
        while True:
            switch, page = admin_form(owner, "/admin/assistant/model/switch")
            text = page_text(page)
            if switch is not None or re.search(r"[Tt]rial (failed|expired|cancelled)", text):
                break
            require(time.monotonic() - began < 95 * 60, "the trial never finished")
            time.sleep(5)
        out["trial"] = {
            "seconds": round(time.monotonic() - began, 1),
            "passed": switch is not None,
            "report": text[:3000],
        }
        if switch is not None:
            began = time.monotonic()
            changed(owner, "/admin/assistant/model/switch")
            out["trial_model_jobs"] = jobs(player, sheet)
            out["trial_model_jobs"]["switch_to_first_answer_seconds"] = round(
                time.monotonic() - began, 1
            )
            began = time.monotonic()
            changed(owner, "/admin/assistant/model/switch-back")
            poll, ready = until_ready(player, sheet, "took 2 damage")
            ready = time.monotonic() - began
            out["switched_back"] = {
                "ready_after_seconds": round(ready, 1),
                **summary(*wait(player, poll)),
            }
        log_text = (directory / "server.log").read_text()
        for phrase in ("took 15 damage", "took 16 damage", "healed 4", "took 3 damage"):
            require(phrase not in log_text, "player text reached the server log")
        out["server_log_assistant_lines"] = [
            line for line in log_text.splitlines() if line.startswith("assistant:")
        ][-60:]
    finally:
        stopped.set()
        stop(process, log)
    print(json.dumps(out, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
