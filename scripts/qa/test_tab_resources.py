import json
import unittest

from tab_resources import FIELDS, InvalidTrace, analyze, point


def traces(count=600, missing=()):
    events = ["0 page 1000", "0 focus-in", "0 page 10000"]
    rows = []
    page = 10000
    for i in range(count + 1):
        if i:
            events.append(f"{i} tab-down 1")
            if i not in missing:
                page = 1000 if page == 10000 else 10000
                events.append(f"{i} page {page}")
            events.append(f"{i} tab-up 1")
        if i % 25 == 0:
            for kind in (("live", "idle") if i % 300 == 0 else ("live",)):
                row = dict.fromkeys(FIELDS, 1)
                row.update(step=i, elapsed=len(rows) * 16, kind=kind, Rss=5000,
                           Pss=1000 + (300 if i == 300 else 0), Swap=0,
                           expected="items-1000" if i % 2 else "items-10000",
                           directory=f"items-{page}")
                rows.append(row)
    events.extend([f"{count} focus-out", f"{count} exit 0"])
    return events, rows


def evaluate(events, rows, expected=600):
    return analyze(events, map(json.dumps, rows), expected)


def extended():
    events, rows = traces(300)
    raw = []
    for line in events:
        stamp, kind, *_ = line.split()
        if kind in ("tab-down", "tab-up"):
            tick = (int(stamp) - 1) * 500
            if kind == "tab-down":
                raw.extend([f"{stamp} mods 4", f"{stamp} tab-down 4 {tick}", f"{stamp} gdk-press 4 0"])
            else:
                raw.extend([f"{stamp} tab-up 4 {tick + 35}", f"{stamp} gdk-release 4 0", f"{stamp} mods 0"])
        else:
            raw.append(line)
    return raw, rows


class ResourceTest(unittest.TestCase):
    def test_gdk_keeps_both_clocks_and_the_original_verdict(self):
        raw, rows = extended()
        raw.remove("1 page 1000")
        raw.insert(raw.index("2 page 10000"), "2 page 1000")
        raw = [s.replace("2 ", "1.001 ", 1) if s.startswith("2 ") else s for s in raw]
        report = analyze(iter(raw), map(json.dumps, rows), 300, gdk=True)
        self.assertEqual(report["timing"]["read_under_10_ms"],
                         [{"step": 2, "keyboard_gap_ms": 500, "reader_gap_ms": 1}])
        self.assertEqual(report["timing"]["keyboard_gap_ms"]["median"], 500)
        self.assertEqual(report["timing"]["reader_gap_ms"]["p95"], 1000)
        self.assertEqual(report["trace"]["title_changes"], 300)
        self.assertEqual(report["trace"]["without_title"], 1)
        self.assertEqual(report["trace"]["multiple_titles"], 1)
        self.assertFalse(report["mismatched_pages"])

    def test_reader_gap_at_large_offsets_is_not_rounded_to_the_cutoff(self):
        raw, rows = extended()
        # The same pair near the end of the run spans a different number of
        # keyboard ticks and reader milliseconds. Preserve both measurements.
        for stamp, listed in [("9999998.009999999", True), ("9999998.010", False)]:
            shifted = []
            for event in raw:
                time, body = event.split(" ", 1)
                if int(time) >= 299:
                    time = "9999998" if time == "299" else stamp
                shifted.append(f"{time} {body}")
            report = analyze(shifted, map(json.dumps, rows), 300, gdk=True)
            gap = {"step": 300, "keyboard_gap_ms": 500, "reader_gap_ms": 9.999999}
            self.assertEqual(report["timing"]["read_under_10_ms"], [gap] if listed else [])
            json.dumps(report)

    def test_idle_minimum_uses_exact_recorded_seconds(self):
        events, rows = traces(300)
        rows[0]["elapsed"] = 1.08
        rows[1]["elapsed"] = 16.08
        self.assertEqual(evaluate(events, rows, 300)["checkpoints"], 15)

    def test_fractionally_long_idle_is_sufficient(self):
        events, rows = traces(300)
        records = list(map(json.dumps, rows))
        elapsed = '"elapsed": 15.00000000000000000000000000001'
        records[1] = records[1].replace('"elapsed": 16', elapsed)
        self.assertEqual(analyze(events, records, 300)["checkpoints"], 15)

    def test_fractionally_short_idle_cannot_round_up(self):
        events, rows = traces(300)
        for short in ("14.9999999999999999", "14.999999999999999999999999999999999"):
            records = list(map(json.dumps, rows))
            records[1] = records[1].replace('"elapsed": 16', '"elapsed": ' + short)
            with self.subTest(short=short), self.assertRaises(InvalidTrace):
                analyze(events, records, 300)

    def test_invalid_clock_exponents_never_leak_input(self):
        row = json.dumps(traces(300)[1][0])
        for bad in ("1e9999999999999999999", "1e-9999999999999999999"):
            with self.subTest(bad=bad):
                with self.assertRaises(InvalidTrace) as exc:
                    point(row.replace('"elapsed": 0', '"elapsed": ' + bad))
                self.assertNotIn(bad, str(exc.exception))

    def test_gdk_missing_events_repeats_and_clock_origin(self):
        raw, rows = extended()
        self.assertEqual(analyze(raw, map(json.dumps, rows), 300, gdk=True)["trace"],
                         evaluate(*traces(300), 300)["trace"])
        for source, bad in [("1 gdk-press 4 0", None), ("1 gdk-press 4 0", "1 gdk-press 4 1"),
                            ("1 tab-down 4 0", "1 tab-down 4 8"), ("1 mods 4", "1 mods 5")]:
            sample = raw.copy()
            index = sample.index(source)
            sample[index:index + 1] = [] if bad is None else [bad]
            with self.subTest(source=source, bad=bad), self.assertRaises(InvalidTrace):
                analyze(sample, map(json.dumps, rows), 300, gdk=True)

    def test_measures_growth_and_recovery_without_a_stability_verdict(self):
        report = evaluate(*traces())
        self.assertEqual(report["checkpoints"], 28)
        self.assertEqual(report["range"]["Pss"], [1000, 1300])
        self.assertEqual(report["first_300"]["Pss"], 300)
        self.assertEqual(report["after_300"]["Pss"], -300)
        self.assertIsNone(evaluate(*traces(300), 300)["after_300"])

    def test_missing_events_are_visible_even_when_checkpoints_match(self):
        report = evaluate(*traces(missing=(1, 2)))
        self.assertFalse(report["mismatched_pages"])
        self.assertEqual(report["trace"]["without_title"], 2)
        report = evaluate(*traces(missing=(25, 26)))
        self.assertEqual(report["mismatched_pages"], [[25, "live"]])

    def test_skips_deltas_with_an_unexpected_idle_page(self):
        report = evaluate(*traces(missing=(218,)))
        self.assertIn([300, "idle"], report["mismatched_pages"])
        self.assertEqual(report["idle"][1]["directory"], "items-1000")
        self.assertIsNone(report["first_300"])
        self.assertIsNone(report["after_300"])

    def test_incomplete_extra_and_reordered_records(self):
        events, rows = traces()
        for sample in [rows[:-1], rows[1:], rows + rows[:1], rows[::-1]]:
            with self.assertRaises(InvalidTrace):
                evaluate(events, sample)
        with self.assertRaises(InvalidTrace):
            evaluate(events, rows, 599)

    def test_rejects_bad_clocks_counters_and_conflicting_evidence(self):
        for update in [dict(elapsed=14.8), dict(elapsed=0), dict(elapsed=float("nan")),
                       dict(elapsed=float("inf")), dict(Pss=True), dict(Pss_Anon=-1),
                       dict(Pss_File=5001), dict(Threads=0), dict(step=False),
                       dict(expected="items-1000"), dict(directory="items-1000"),
                       dict(extra="sensitive text")]:
            events, rows = traces()
            rows[1].update(update)
            with self.subTest(update=update), self.assertRaises(InvalidTrace) as exc:
                evaluate(events, rows)
            self.assertNotIn("sensitive text", str(exc.exception))

    def test_duplicate_and_malformed_fields(self):
        row = json.dumps(traces()[1][0])
        for bad in [row[:-1] + ', "step": 0}', '[1]', 'null', '{']:
            with self.assertRaises(InvalidTrace):
                point(bad)


if __name__ == "__main__":
    unittest.main()
