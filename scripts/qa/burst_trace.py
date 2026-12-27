"""Check Ctrl+Tab bursts in a filtered Wayland and GDK trace.

A queue can deliver two complete keystrokes before a client handles either.
Compare pages per burst, not per individual arrival, in that test. Only the
two synthetic directories are recognized. No raw GTK debug log is accepted.
"""

import argparse
from collections import Counter
from decimal import Decimal
import json
import re
import sys

from tab_trace import InvalidTrace


LINE = re.compile(
    r"([0-9]{1,7}(?:\.[0-9]{1,9})?) "
    r"(page (?:1000|10000)|tab-(?:down|up) 4 \d{1,10}|"
    r"gdk-(?:press|release) 4 0|focus-in|focus-out|exit 0|mods \d{1,2})"
)
KEYS = ("tab-down", "gdk-press", "tab-up", "gdk-release")
PAIR_LIMIT_S = Decimal("0.010")
BURST_SEPARATION_S = Decimal("0.500")


def check(lines, expected, pairs, *, observe=None):
    if not 1 <= expected <= 100_000 or (pairs and expected % 2):
        raise InvalidTrace("invalid number of expected key presses")
    previous_time = Decimal(0)
    previous_tick = -1
    focused = started = exited = False
    page = count = phase = ctrl = 0
    batch_size = 2 if pairs else 1
    counts = []
    setup = 0
    first = Decimal(0)
    pending_titles = 0
    for number, line in enumerate(lines, 1):
        match = LINE.fullmatch(line.rstrip("\r\n"))
        if not match or exited or number > expected * 12 + 100:
            raise InvalidTrace(f"unexpected record at line {number}")
        now, fields = Decimal(match[1]), match[2].split()
        if now < previous_time:
            raise InvalidTrace("nonmonotonic arrival time")
        previous_time = now
        action = fields[0]
        if action == "focus-in":
            if started:
                raise InvalidTrace("more than one keyboard entry")
            started = focused = True
        elif action == "focus-out":
            if not focused or count != expected or phase:
                raise InvalidTrace("keyboard left before all keys were released")
            focused = False
        elif action == "exit":
            if not started or focused:
                raise InvalidTrace("missing keyboard leave")
            exited = True
        elif action == "mods":
            ctrl = int(fields[1])
        elif action == "page":
            size = int(fields[1])
            if size != (1000 if page in (0, 10000) else 10000):
                raise InvalidTrace("wrong initial page or repeated title")
            page = size
            if not counts:
                if setup == 2:
                    raise InvalidTrace("unexpected setup state")
                setup += 1
            elif not focused:
                raise InvalidTrace("title after focus left")
            else:
                # A queued pair may produce both titles after the second press.
                # A title cannot count toward a press GDK has not seen yet.
                if not pending_titles:
                    raise InvalidTrace("title change before corresponding GDK press")
                pending_titles -= 1
                counts[-1] += 1
        else:
            if not focused or action != KEYS[phase] or ctrl != 4:
                raise InvalidTrace("wrong focus, modifiers or key order")
            if action in ("tab-down", "tab-up"):
                tick = int(fields[2])
                if tick < previous_tick or tick > 2**32 - 1:
                    raise InvalidTrace("nonmonotonic keyboard time")
                previous_tick = tick
            if action == "gdk-press":
                pending_titles += 1
            if action == "tab-down":
                if not count and previous_tick != 0:
                    raise InvalidTrace("missing initial keyboard time origin")
                if not count and setup != 2:
                    raise InvalidTrace("missing initial page pair")
                if count % batch_size == 0:
                    if pairs and count and now - first <= BURST_SEPARATION_S:
                        raise InvalidTrace("insufficient separation between bursts")
                    first = now
                    counts.append(0)
                elif now - first >= PAIR_LIMIT_S:
                    raise InvalidTrace("two presses were not delivered together")
                count += 1
            phase = (phase + 1) % len(KEYS)
        if observe is not None:
            observe(match[1], fields)
    if not exited or count != expected or phase:
        raise InvalidTrace("incorrect count or incomplete run")
    return {
        "presses": count,
        "per_burst": batch_size,
        "bursts": len(counts),
        "title_changes": sum(counts),
        "changes_per_burst": dict(sorted(Counter(counts).items())),
        "different_bursts": [i for i, n in enumerate(counts, 1) if n != batch_size],
        "last_items": page,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--expected", type=int, required=True)
    parser.add_argument("--pairs", action="store_true")
    args = parser.parse_args()
    try:
        summary = check(sys.stdin, args.expected, args.pairs)
    except InvalidTrace as error:
        parser.error(str(error))
    print(json.dumps(summary, sort_keys=True))
    return int(bool(summary["different_bursts"]))


if __name__ == "__main__":
    sys.exit(main())
