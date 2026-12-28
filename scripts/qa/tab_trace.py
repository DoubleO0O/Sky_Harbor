"""Check a filtered, single-window Ctrl+Tab trace from synthetic directories.

Read the observer's event labels only. The two initial page titles identify
states in this controlled test, never windows or input recipients. A title
change is not a presented frame. Confirm selections separately in the UI.
"""

import argparse
from collections import Counter
from dataclasses import dataclass, field
from decimal import Decimal
import json
import re
import sys


class InvalidTrace(ValueError):
    """Insufficient or inconsistent evidence. Do not report a switch count."""


LINE = re.compile(
    r"([0-9]{1,7}(?:\.[0-9]{1,9})?) "
    r"(page (?:1000|10000)|tab-(?:down|up) [01]|focus-in|focus-out|exit 0)"
)


@dataclass
class Stroke:
    # Preserve the recorded order even when nearby decimal timestamps
    # cannot be distinguished as binary floats. Convert only for JSON.
    pressed: Decimal
    released: Decimal | None = None
    titles: list[tuple[Decimal, int]] = field(default_factory=list)


def parse(lines, expected):
    if not 1 <= expected <= 100_000:
        raise InvalidTrace("expected count outside the test range")
    strokes = []
    focused = False
    started = False
    exited = False
    setup = []
    previous = Decimal(0)
    for line_no, line in enumerate(lines, 1):
        match = LINE.fullmatch(line.rstrip("\r\n"))
        if not match or exited or line_no > expected * 5 + 10:
            raise InvalidTrace(f"unexpected record at line {line_no}")
        now, event = Decimal(match[1]), match[2]
        if now < previous:
            raise InvalidTrace(f"nonmonotonic clock at line {line_no}")
        previous = now
        if event == "focus-in":
            if started:
                raise InvalidTrace("extra keyboard entry")
            focused = started = True
        elif event == "focus-out":
            if not focused or not strokes or strokes[-1].released is None:
                raise InvalidTrace("unexpected keyboard leave")
            focused = False
        elif event == "exit 0":
            if focused or not strokes:
                raise InvalidTrace("missing window exit sequence")
            exited = True
        elif event.startswith("page "):
            size = int(event.split()[1])
            if not strokes:
                setup.append(size)
            elif focused:
                strokes[-1].titles.append((now, size))
            else:
                raise InvalidTrace("title after keyboard leave")
        elif not focused or setup != [1000, 10000] or not event.endswith(" 1"):
            raise InvalidTrace("unfocused, wrong initial pages or missing Control")
        elif event == "tab-down 1":
            if strokes and strokes[-1].released is None:
                raise InvalidTrace("overlapping or repeated Tab presses")
            strokes.append(Stroke(now))
        else:
            if not strokes or strokes[-1].released is not None:
                raise InvalidTrace("unmatched Tab release")
            strokes[-1].released = now
    if not exited or len(strokes) != expected:
        raise InvalidTrace("incomplete run or incorrect event count")
    return strokes


def summarize(strokes):
    counts = Counter()
    previous = 10000
    anomaly = []
    parity_errors = 0
    for step, stroke in enumerate(strokes, 1):
        sizes = []
        for when, size in stroke.titles:
            if size == previous:
                raise InvalidTrace("title repeated without a directory change")
            previous = size
            sizes.append(size)
        if previous != (1000 if step % 2 else 10000):
            parity_errors += 1
        if not sizes:
            counts["without_title"] += 1
        elif len(sizes) > 1:
            counts["multiple_titles"] += 1
        elif stroke.titles[0][0] <= stroke.released:
            counts["title_by_release"] += 1
        else:
            counts["title_after_release"] += 1
        if len(sizes) != 1:
            anomaly.append({
                "step": step,
                "pressed_s": float(stroke.pressed),
                "released_s": float(stroke.released),
                "titles": sizes,
            })
    return {
        "strokes": len(strokes),
        "title_changes": sum(len(s.titles) for s in strokes),
        "title_by_release": counts["title_by_release"],
        "title_after_release": counts["title_after_release"],
        "without_title": counts["without_title"],
        "multiple_titles": counts["multiple_titles"],
        "different_from_expected": parity_errors,
        "last_items": previous,
        "anomalies": anomaly,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--expected", type=int, required=True)
    args = parser.parse_args()
    try:
        result = summarize(parse(sys.stdin, args.expected))
    except InvalidTrace as exc:
        print(f"INCONCLUSIVE: {exc}", file=sys.stderr)
        return 2
    print(json.dumps(result, indent=2))
    return 1 if result["anomalies"] else 0


if __name__ == "__main__":
    sys.exit(main())
