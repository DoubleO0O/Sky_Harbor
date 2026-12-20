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
