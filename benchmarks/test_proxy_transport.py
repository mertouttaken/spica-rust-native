import unittest

from proxy_transport import MODES, matched_windows, summarize


class ProxyTransportTest(unittest.TestCase):
    def test_matches_both_cpu_lanes_without_reusing_windows(self):
        def row(server, bot, skew=0):
            return {"server_background": server, "bot_background": bot, "boundary_ms": skew}

        triplet = [
            [row(10, 30), row(60, 70), row(90, 70, 101)],
            [row(60, 77), row(11, 31), row(90, 70)],
            [row(89, 70), row(62, 70), row(10, 29)],
        ]
        rounds = [[{"mode": mode, "windows": windows} for mode, windows in zip(MODES, triplet)]]
        matches = matched_windows(rounds)
        self.assertEqual([m["windows"] for m in matches], [[1, 2, 3]])
        self.assertEqual(matches[0]["gaps_pp"], [1, 2])

    def test_uses_other_rounds_only_after_preferred_same_round_windows(self):
        loads = ((15, 11, 11), (11, 19, 19), (39, 12, 50))
        rounds = [[{"mode": mode, "windows": [{"server_background": load, "bot_background": load,
                                              "boundary_ms": 0}]} for mode, load in zip(MODES, group)]
                  for group in loads]
        self.assertEqual([m["rounds"] for m in matched_windows(rounds)], [[1, 1, 1]])

        rounds[1][2]["windows"][0].update(server_background=13, bot_background=13)
        self.assertEqual([m["rounds"] for m in matched_windows(rounds)], [[1, 1, 1], [2, 3, 2]])

    def test_uses_separate_cpu_and_packet_clock_durations(self):
        row = {"ticks": [6, 9, 12], "seconds": 10, "traffic_seconds": 9, "packets": 900,
               "entity_packets": 450, "wire_bytes": 9 * 1024, "jvm_cpu": 4, "rust_cpu": 2, "merged": 3}
        row = summarize([row])
        self.assertEqual((row["mspt"], row["p99_ms"]), (9, 12))
        self.assertEqual((row["jvm_cpu_per_20s"], row["rust_cpu_per_20s"]), (8, 4))
        self.assertEqual((row["packets_per_s"], row["wire_kib_per_s"], row["merged"]), (100, 1, 3))
