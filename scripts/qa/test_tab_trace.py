import unittest

from tab_trace import InvalidTrace, parse, summarize


def evaluate(events, count=2):
    lines = [f"{i/1000:.3f} {s}" for i, s in enumerate(events)]
    return summarize(parse(lines, count))


SETUP = ["page 1000", "focus-in", "page 10000"]
FIRST = ["tab-down 1", "page 1000", "tab-up 1"]
SECOND = ["tab-down 1", "tab-up 1", "page 10000"]
END = ["focus-out", "exit 0"]


class TabTraceTest(unittest.TestCase):
    def test_both_orders(self):
        result = evaluate(SETUP + FIRST + SECOND + END)
        self.assertFalse(result["anomalies"])
        self.assertEqual(result["title_by_release"], 1)
        self.assertEqual(result["title_after_release"], 1)
        self.assertEqual(result["different_from_expected"], 0)

    def test_two_losses_can_cancel_between_checkpoints(self):
        result = evaluate(SETUP + ["tab-down 1", "tab-up 1"] * 2 + END)
        self.assertEqual(result["without_title"], 2)
        self.assertEqual(result["last_items"], 10000)
        self.assertEqual(result["different_from_expected"], 1)
        self.assertEqual([s["step"] for s in result["anomalies"]], [1, 2])

    def test_counts_cannot_substitute_for_pairing(self):
        result = evaluate(SETUP + FIRST + ["page 10000"] + SECOND[:2] + END)
        self.assertEqual(result["strokes"], result["title_changes"])
        self.assertEqual(result["without_title"], 1)
        self.assertEqual(result["multiple_titles"], 1)

    def test_rejects_malformed_or_incomplete_runs(self):
        for events in [
            SETUP[::-1] + FIRST + SECOND + END,
            SETUP + FIRST + FIRST + END,
            SETUP + FIRST + SECOND + END[:-1],
            SETUP + FIRST + SECOND + END + ["exit 0"],
            SETUP + FIRST + ["tab-down 0", "tab-up 0"] + END,
            SETUP + FIRST + SECOND[:1] + END,
            SETUP + FIRST + ["tab-down 1"] + SECOND + END,
            SETUP + FIRST + ["tab-up 1"] + SECOND + END,
            SETUP + FIRST + ["focus-out", "focus-in"] + SECOND + END,
            SETUP + FIRST + SECOND + ["other text"] + END,
            SETUP + FIRST + END,
        ]:
            with self.subTest(events=events), self.assertRaises(InvalidTrace):
                evaluate(events)

    def test_long_running_clock_preserves_nanosecond_order(self):
        start = ["0 page 1000", "0 focus-in", "0 page 10000"]
        stop = ["9999999 focus-out", "9999999 exit 0"]
        pressed = "9999998 tab-down 1"
        released = "9999998.000000001 tab-up 1"
        title = "9999998.000000002 page 1000"
        result = summarize(parse(start + [pressed, released, title] + stop, 1))
        self.assertEqual(result["title_after_release"], 1)
        with self.assertRaisesRegex(InvalidTrace, "nonmonotonic"):
            parse(start + [pressed, title, released] + stop, 1)

    def test_rejects_clock_reversal_without_echoing_input(self):
        with self.assertRaisesRegex(InvalidTrace, "nonmonotonic"):
            parse(["2 page 1000", "1 focus-in"], 1)
        with self.assertRaises(InvalidTrace) as result:
            parse(["1 do not echo"], 1)
        self.assertNotIn("echo", str(result.exception))


if __name__ == "__main__":
    unittest.main()
