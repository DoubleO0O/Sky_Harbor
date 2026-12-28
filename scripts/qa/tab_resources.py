"""Cross-check T8 event and /proc logs. All sizes are KiB, times are seconds.

Reports observed deltas only. RSS and PSS do not measure live allocations.
The two monotonic clocks start separately, so match by step and observed page.
"""
import argparse
from decimal import ROUND_FLOOR, Decimal, DecimalException, localcontext
import json
import statistics
import sys

import burst_trace
from tab_trace import InvalidTrace, parse, summarize


FIELDS = ("Rss", "Pss", "Pss_Anon", "Pss_File", "Private_Dirty", "Anonymous",
          "VmHWM", "VmRSS", "Swap", "Threads", "fds")
KEYS = set(FIELDS) | {"step", "kind", "elapsed", "directory", "expected"}


def unique(pairs):
    record = dict(pairs)
    if len(record) != len(pairs):
        raise InvalidTrace("duplicate field")
    return record


def point(line):
    try:
        row = json.loads(line, object_pairs_hook=unique, parse_float=Decimal)
    except (ValueError, RecursionError, DecimalException):
        raise InvalidTrace("invalid resource record") from None
    if not isinstance(row, dict) or row.keys() != KEYS:
        raise InvalidTrace("unexpected resource fields")
    for key in (*FIELDS, "step"):
        if type(row[key]) is not int or not 0 <= row[key] < 2**63:
            raise InvalidTrace("invalid resource counter")
    elapsed = row["elapsed"]
    if type(elapsed) not in (Decimal, int) or not 0 <= elapsed < 2**63:
        raise InvalidTrace("invalid elapsed time")
    if min(row["Threads"], row["fds"], row["Rss"], row["Pss"]) == 0:
        raise InvalidTrace("empty process sample")
    if row["Pss"] > row["Rss"] or max(row["Pss_Anon"], row["Pss_File"]) > row["Pss"]:
        raise InvalidTrace("inconsistent rollup")
    return row


def sufficient_idle(start, end):
    # The threshold is an integer. Rounding down keeps a wait just under
    # 15 seconds below the cutoff, even for very long fractional inputs.
    with localcontext() as context:
        context.prec = 28
        context.rounding = ROUND_FLOOR
        return end - start >= 15


def gdk_strokes(events, expected):
    """Validate the complete GDK stream before using its Wayland subset."""
    if expected < 2:
        raise InvalidTrace("at least two presses needed to compare gaps")
    simple = []
    ticks = []

    def record(stamp, fields):
        kind = fields[0]
        if kind == "tab-down":
            ticks.append(int(fields[2]))
        if kind in ("tab-down", "tab-up"):
            simple.append(f"{stamp} {kind} 1")
        elif kind in ("page", "focus-in", "focus-out", "exit"):
            simple.append(" ".join([stamp, *fields]))

    burst_trace.check(events, expected, False, observe=record)
    if ticks[0] != 0:
        raise InvalidTrace("missing initial keyboard time origin")
    strokes = parse(simple, expected)
    keyboard = [b - a for a, b in zip(ticks, ticks[1:])]
    pipe = [float(1000 * (b.pressed - a.pressed)) for a, b in zip(strokes, strokes[1:])]

    def distribution(ms):
        values = sorted(ms)
        return {"min": values[0], "median": statistics.median(values),
                "p95": values[(95 * len(values) - 1) // 100], "max": values[-1]}

    # Compare gaps within each clock. Their epochs are unrelated. Keep both
    # intervals so closely read records never erase a failed one-key check.
    return strokes, {
        "keyboard_gap_ms": distribution(keyboard),
        "reader_gap_ms": distribution(pipe),
        "read_under_10_ms": [
            {"step": step, "keyboard_gap_ms": key, "reader_gap_ms": read}
            for step, (key, read) in enumerate(zip(keyboard, pipe), 2) if read < 10
        ],
    }


def analyze(events, resources, expected, *, gdk=False):
    if expected < 300 or expected % 300:
        raise InvalidTrace("expected count must include complete 300-step intervals")
    if gdk:
        strokes, timing = gdk_strokes(events, expected)
    else:
        strokes = parse(events, expected)
    trace = summarize(strokes)
    pages = [10000]
    for stroke in strokes:
        pages.append(stroke.titles[-1][1] if stroke.titles else pages[-1])

    rows, idle, mismatches = [], [], []
    lines = iter(resources)
    for step in range(0, expected + 1, 25):
        for kind in (("live", "idle") if step % 300 == 0 else ("live",)):
            row = point(next(lines, ""))
            if (row["step"], row["kind"]) != (step, kind):
                raise InvalidTrace("unexpected checkpoint order")
            if rows and row["elapsed"] <= rows[-1]["elapsed"]:
                raise InvalidTrace("nonmonotonic resource clock")
            if kind == "idle" and not sufficient_idle(rows[-1]["elapsed"], row["elapsed"]):
                raise InvalidTrace("short idle interval")
            if row["expected"] != ("items-1000" if step % 2 else "items-10000"):
                raise InvalidTrace("incorrect checkpoint plan")
            if row["directory"] != f"items-{pages[step]}":
                raise InvalidTrace("resource and event logs disagree on active page")
            if row["directory"] != row["expected"]:
                mismatches.append([step, kind])
            if kind == "idle":
                idle.append(row)
            rows.append(row)
    if next(lines, None) is not None:
        raise InvalidTrace("extra resource records")

    def delta(start, end):
        # A missed switch can leave a much smaller directory on screen.
        if any(item["directory"] != item["expected"] for item in (start, end)):
            return None
        return {key: end[key] - start[key] for key in FIELDS}

    return {
        **({"timing": timing} if gdk else {}),
        "trace": trace,
        "checkpoints": len(rows),
        "mismatched_pages": mismatches,
        "range": {k: [min(r[k] for r in rows), max(r[k] for r in rows)] for k in FIELDS},
        "idle": [{k: row[k] for k in ("step", "directory", *FIELDS)} for row in idle],
        "first_300": delta(idle[0], idle[1]),
        "after_300": delta(idle[1], idle[-1]) if len(idle) > 2 else None,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--expected", required=True, type=int)
    parser.add_argument("--gdk", action="store_true",
                        help="require a complete watch_tabs.py --gdk event stream")
    parser.add_argument("events")
    parser.add_argument("resources")
    args = parser.parse_args()
    try:
        with open(args.events, encoding="ascii") as events, open(args.resources, encoding="ascii") as rows:
            report = analyze(events, rows, args.expected, gdk=args.gdk)
    except InvalidTrace as exc:
        print(f"INCONCLUSIVE: {exc}", file=sys.stderr)
        return 2
    except (OSError, UnicodeError):
        print("INCONCLUSIVE: cannot read inputs", file=sys.stderr)
        return 2
    print(json.dumps(report, indent=2))
    return int(bool(report["trace"]["anomalies"] or report["mismatched_pages"]))


if __name__ == "__main__":
    sys.exit(main())
