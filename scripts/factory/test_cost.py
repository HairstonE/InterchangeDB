import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import cost  # noqa: E402

M = 1_000_000
START, END = "2026-12-06T10:00:00Z", "2026-12-06T11:00:00Z"
INSIDE = "2026-12-06T10:30:00.000Z"


def line(message_id, model, when, input_=0, output=0, write=0, read=0, split=None, key="id"):
    usage = {"input_tokens": input_, "output_tokens": output,
             "cache_creation_input_tokens": write, "cache_read_input_tokens": read}
    if split is not None:
        usage["cache_creation"] = {"ephemeral_5m_input_tokens": split[0], "ephemeral_1h_input_tokens": split[1]}
    message = {"model": model, "usage": usage}
    if key == "id":
        message["id"] = message_id
    return json.dumps({"type": "assistant", "timestamp": when, "requestId": "req_" + message_id,
                       "uuid": "u_" + message_id, "message": message})


class CostTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        root = Path(self.temp.name)
        self.logs, self.droid = root / "logs", root / "droid"
        (self.logs / "sess" / "subagents").mkdir(parents=True)
        self.droid.mkdir()
        cost.LOG_DIR, cost.DROID_DIR = str(self.logs), str(self.droid)

    def tearDown(self):
        self.temp.cleanup()

    def write_log(self, lines, name="a.jsonl"):
        (self.logs / name).write_text("\n".join(lines) + "\n")

    def row(self, model, **kw):
        return cost.cost_block(START, END, **kw)["claude_code"]["by_model"][model]

    def test_window_edges(self):
        # Covers: start inclusive, end exclusive, and one line outside on each side.
        self.write_log([
            line("m0", "claude-sonnet-5-5", "2026-12-06T09:59:59.999Z", input_=1),
            line("m1", "claude-sonnet-5-5", "2026-12-06T10:00:00Z", input_=10),
            line("m2", "claude-sonnet-5-5", "2026-12-06T10:59:59.999Z", input_=100),
            line("m3", "claude-sonnet-5-5", "2026-12-06T11:00:00Z", input_=1000),
        ])
        row = self.row("claude-sonnet-5-5")
        self.assertEqual((row["input"], row["responses"]), (110, 2))

    def test_dedup_streamed_lines_and_subagent_folder(self):
        # Covers: three lines of one message id count once (output = max, input once); the
        # subagent folder is read; a line with no message id falls back to requestId.
        self.write_log([
            line("m1", "claude-sonnet-5-5", INSIDE, input_=5, output=2, read=7),
            line("m1", "claude-sonnet-5-5", INSIDE, input_=5, output=9, read=7),
            line("m1", "claude-sonnet-5-5", INSIDE, input_=5, output=9, read=7),
        ])
        (self.logs / "sess" / "subagents" / "agent-x.jsonl").write_text(
            line("s1", "claude-sonnet-5-5", INSIDE, output=4) + "\n"
            + line("s2", "claude-sonnet-5-5", INSIDE, output=1, key="request") + "\n"
            + line("s2", "claude-sonnet-5-5", INSIDE, output=1, key="request") + "\n")
        row = self.row("claude-sonnet-5-5")
        self.assertEqual((row["input"], row["output"], row["cache_read"], row["responses"]), (5, 9 + 4 + 1, 7, 3))

    def test_cache_write_split_and_fallback(self):
        # Covers: the 5m/1h split is used when present; without it all writes count as 5m;
        # a total larger than the split puts the remainder in 5m.
        self.write_log([
            line("a", "claude-sonnet-5-5", INSIDE, write=300, split=(100, 200)),
            line("b", "claude-sonnet-5-5", INSIDE, write=50),
            line("c", "claude-sonnet-5-5", INSIDE, write=40, split=(10, 20)),
        ])
        row = self.row("claude-sonnet-5-5")
        self.assertEqual((row["cache_write_5m"], row["cache_write_1h"]), (100 + 50 + 20, 200 + 20))

    def test_dollar_arithmetic_by_hand(self):
        # Covers: price x tokens for every field. One million of each on claude-sonnet-5-5:
        # 2.00 input + 10.00 output + 2.50 write5m + 4.00 write1h + 0.10 read = 18.60.
        self.write_log([line("a", "claude-sonnet-5-5", INSIDE, input_=M, output=M, split=(M, M), write=2 * M, read=M)])
        block = cost.cost_block(START, END)
        self.assertAlmostEqual(block["claude_code"]["by_model"]["claude-sonnet-5-5"]["usd"], 18.60)
        self.assertAlmostEqual(block["usd_api_equivalent"], 18.60)
        self.assertEqual(block["prices_retrieved"], cost.load_prices()["retrieved"])

    def test_prefix_price_match(self):
        # Covers: a dated haiku id uses the claude-haiku-4-5 price (1.00 in, 5.00 out per M);
        # claude-sonnet-5-5 is not mistaken for claude-sonnet-5 (2.00 in, but read 0.10 not 0.20);
        # an unknown later version is not matched to a shorter key.
        self.write_log([
            line("h", "claude-haiku-4-5-20251001", INSIDE, input_=M, output=M),
            line("s", "claude-sonnet-5-5", INSIDE, read=M),
            line("x", "claude-sonnet-5-6", INSIDE, input_=M),
        ])
        block = cost.cost_block(START, END)
        rows = block["claude_code"]["by_model"]
        self.assertAlmostEqual(rows["claude-haiku-4-5-20251001"]["usd"], 6.0)
        self.assertAlmostEqual(rows["claude-sonnet-5-5"]["usd"], 0.10)
        self.assertIsNone(rows["claude-sonnet-5-6"]["usd"])

    def test_unpriced_model(self):
        # Covers: an unknown model reports tokens, usd null, is listed in "unpriced", adds no dollars.
        self.write_log([line("u", "mystery-model", INSIDE, input_=123),
                        line("p", "claude-sonnet-5-5", INSIDE, input_=M)])
        block = cost.cost_block(START, END)
        self.assertEqual(block["unpriced"], ["mystery-model"])
        self.assertEqual(block["claude_code"]["by_model"]["mystery-model"]["input"], 123)
        self.assertAlmostEqual(block["usd_api_equivalent"], 2.0)

    def test_malformed_lines_are_skipped_and_counted(self):
        # Covers: bad JSON, a missing usage object, and a bad timestamp never raise; each counts once.
        # A non-assistant line and a blank line are not counted as skipped.
        self.write_log([
            "{not json",
            json.dumps({"type": "assistant", "timestamp": INSIDE, "message": {"model": "m"}}),
            line("t", "claude-sonnet-5-5", "yesterday-ish", input_=1),
            json.dumps({"type": "user", "message": {"content": "x"}}),
            "",
            line("ok", "claude-sonnet-5-5", INSIDE, input_=1),
        ])
        block = cost.cost_block(START, END)
        self.assertEqual(block["skipped_lines"], 3)
        self.assertEqual(block["claude_code"]["by_model"]["claude-sonnet-5-5"]["responses"], 1)

    def write_droid(self, name, started, model, task, **usage):
        wrapper = {"started_at": started, "finished_at": started, "model": model, "task": task,
                   "droid": {"type": "result", "usage": usage}}
        (self.droid / name).write_text(json.dumps(wrapper))

    def test_droid_wrapper_ingestion(self):
        # Covers: tokens and credits summed per model, cache writes counted as 5m, dollars
        # (1M in on sonnet-5-5 = 2.00, 1M write = 2.50), the task filter, the window, an
        # unpriced Droid model, and a broken file counted as skipped.
        self.write_droid("1.json", INSIDE, "claude-sonnet-5-5", 7, input_tokens=M,
                         cache_creation_input_tokens=M, factory_credits=45075)
        self.write_droid("2.json", INSIDE, "claude-sonnet-5-5", 8, input_tokens=5, factory_credits=1)
        self.write_droid("3.json", "2026-12-06T12:00:00Z", "claude-sonnet-5-5", 7, input_tokens=99)
        self.write_droid("4.json", INSIDE, "glm-x", 7, input_tokens=3, factory_credits=2)
        (self.droid / "5.json").write_text("{broken")
        block = cost.cost_block(START, END, task=7)
        self.assertEqual(block["droid"]["runs"], 2)
        self.assertEqual(block["droid"]["factory_credits"], 45077)
        self.assertEqual(block["droid"]["by_model"]["claude-sonnet-5-5"]["cache_write_5m"], M)
        self.assertAlmostEqual(block["droid"]["usd"], 4.50)
        self.assertEqual(block["unpriced"], ["glm-x"])
        self.assertEqual(block["skipped_lines"], 1)
        self.assertEqual(cost.cost_block(START, END)["droid"]["runs"], 3)


if __name__ == "__main__":
    unittest.main()
