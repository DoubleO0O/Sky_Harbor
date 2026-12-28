import unittest

from burst_trace import InvalidTrace, check


def stroke(n):
    return [f"tab-down 4 {n}", "gdk-press 4 0", f"tab-up 4 {n+1}", "gdk-release 4 0"]


def samples(groups):
    yield "0 page 1000"
    yield "0.01 focus-in"
    yield "0.2 page 10000"
    yield "0.3 mods 4"
    for offset, group in enumerate(groups, 1):
        for index, line in enumerate(group):
            yield f"{offset + index/1000:.3f} {line}"
    yield "5 focus-out"
    yield "6 exit 0"


PAGES = ["page 1000", "page 10000"]
PAIR = stroke(0) + stroke(2)
SECOND = stroke(4) + stroke(6)


class BurstTraceTests(unittest.TestCase):
    def test_two_presses_before_dispatch(self):
        rows = list(samples([PAIR + PAGES, SECOND + PAGES]))
        result = check(rows, 4, True)
        self.assertEqual(result["changes_per_burst"], {2: 2})
        self.assertEqual(result["different_bursts"], [])
        self.assertEqual(check(rows, 4, False)["different_bursts"], [1, 2, 3, 4])

    def test_losses_can_cancel_each_other(self):
        rows = samples([PAIR + PAGES[:1], SECOND + PAGES[1:]])
        result = check(rows, 4, True)
        self.assertEqual(result["title_changes"], 2)
        self.assertEqual(result["last_items"], 10000)
        self.assertEqual(result["different_bursts"], [1, 2])

    def test_total_alone_does_not_show_correct_bursts(self):
        rows = samples([PAIR, SECOND + PAGES * 2])
        result = check(rows, 4, True)
        self.assertEqual(result["title_changes"], 4)
        self.assertEqual(result["different_bursts"], [1, 2])

    def test_individual_delivery(self):
        rows = samples([stroke(0) + PAGES[:1], stroke(2) + PAGES[1:]])
        self.assertEqual(check(rows, 2, False)["different_bursts"], [])
        with self.assertRaises(InvalidTrace):
            check(samples([stroke(0), stroke(2)]), 2, True)

    def test_a_title_cannot_outrun_the_matching_gdk_press(self):
        first, second = stroke(0), stroke(2)
        for group in [
            first[:1] + PAGES[:1] + first[1:] + second + PAGES[1:],
            first + PAGES + second,
            first + second[:1] + PAGES + second[1:],
        ]:
            with self.subTest(group=group), self.assertRaisesRegex(InvalidTrace, "GDK press"):
                check(samples([group]), 2, True)

        # The first reply may arrive while the next press is being decoded.
        group = first + second[:1] + PAGES[:1] + second[1:] + PAGES[1:]
        self.assertEqual(check(samples([group]), 2, True)["different_bursts"], [])
        group = first[:2] + PAGES[:1] + first[2:] + second + PAGES[1:]
        self.assertEqual(check(samples([group]), 2, False)["different_bursts"], [])

    def test_records_from_the_same_clock_tick_keep_their_input_order(self):
        rows = list(samples([PAIR + PAGES]))
        rows = [("1 " + x.split(" ", 1)[1]) if x.startswith("1.") else x for x in rows]
        self.assertEqual(check(rows, 2, True)["different_bursts"], [])
        page = rows.pop(rows.index("1 page 1000"))
        rows.insert(rows.index("1 gdk-press 4 0"), page)
        with self.assertRaisesRegex(InvalidTrace, "GDK press"):
            check(rows, 2, True)

    def test_keyboard_clock_origin_is_required_for_single_and_paired_runs(self):
        for pairs in (True, False):
            with self.subTest(pairs=pairs), self.assertRaisesRegex(InvalidTrace, "origin"):
                check(samples([SECOND + PAGES]), 2, pairs)

    def test_pair_boundaries_use_exact_recorded_timestamps(self):
        def at(t, lines):
            return [f"{t} {event}" for event in lines]

        start = list(samples([]))[:4]
        end = ["9999999.5 focus-out", "9999999.6 exit 0"]
        for t in ("2", "3", "9999998"):
            first = start + at(t, stroke(0))
            with self.subTest(t=t):
                pair = first + at(t + ".009999999", stroke(2) + PAGES)
                self.assertEqual(check(pair + end, 2, True)["different_bursts"], [])
                with self.assertRaisesRegex(InvalidTrace, "delivered together"):
                    check(first + at(t + ".010", stroke(2) + PAGES) + end, 2, True)
                with self.assertRaisesRegex(InvalidTrace, "separation"):
                    check(pair + at(t + ".5", SECOND + PAGES) + end, 4, True)
                both = pair + at(t + ".500000001", SECOND + PAGES) + end
                self.assertEqual(check(both, 4, True)["different_bursts"], [])

    def test_fails_closed_on_ambiguous_evidence(self):
        rows = list(samples([PAIR + PAGES]))
        for bad in [
            rows[:-1], rows[1:], rows + ["7 exit 0"], rows[:2] + rows[3:],
            rows[:4] + ["0.4 page 1000"] + rows[4:],
            rows[:6] + rows[7:], rows[:8] + ["1.003 focus-out"] + rows[8:],
            rows[:4] + ["0.4 mods 0"] + rows[4:],
            rows[:4] + ["0.4 gdk-press 4 1"] + rows[4:],
            rows[:4] + ["0.4 sensitive"] + rows[4:],
            list(samples([PAIR + ["page 10000"]])),
            list(samples([SECOND + stroke(0)])),
        ]:
            with self.subTest(bad=bad), self.assertRaises(InvalidTrace) as error:
                check(bad, 2, True)
            self.assertNotIn("sensitive", str(error.exception))


if __name__ == "__main__":
    unittest.main()
