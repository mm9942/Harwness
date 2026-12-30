import math
import unittest

from graph_cpu_v1 import COUNT, LAYERS, MAGIC, encode, logits, advice


def fixture():
    # Three independent branches, integer arithmetic for exact cross-language checks.
    w = [0.0] * COUNT
    offsets = []
    cursor = 0
    for inputs, outputs in LAYERS:
        offsets.append(cursor)
        cursor += outputs * (inputs + 1)

    def set_weight(layer, out, feature, value):
        inputs, _ = LAYERS[layer]
        w[offsets[layer] + out * (inputs + 1) + 1 + feature] = value

    set_weight(0, 0, 0, 1)
    set_weight(1, 0, 0, 1)
    set_weight(1, 1, 16, 2)
    set_weight(1, 2, 32, 3)
    set_weight(2, 0, 0, 1)
    for i in range(3):
        set_weight(3, i, i, 1)
        set_weight(4, i + 1, i, 1)
    set_weight(3, 3, 16, 1)
    set_weight(4, 4, 3, 1)
    nodes = [[0.0] * 24 for _ in range(6)]
    nodes[0][0], nodes[1][0] = 2.0, 6.0
    edges = [[0.0] * 6 for _ in range(6)]
    edges[1][0] = 1.0
    return w, nodes, edges, [True, True, False, False, False, False], [9.0] + [0.0] * 14


class TestGraphCpu(unittest.TestCase):
    def test_exact_directional_and_global_paths(self):
        w, nodes, edges, mask, g = fixture()
        self.assertEqual(len(encode(w)), len(MAGIC) + COUNT * 4)
        self.assertEqual(logits(encode(w), nodes, edges, mask, g), [0, 4, 2, 9, 9, 0, 0, 0, 0, 0])
        self.assertEqual(advice(logits(encode(w), nodes, edges, mask, g)), 0)
        edges[1][0], edges[0][1] = 0.0, 1.0
        self.assertEqual(logits(encode(w), nodes, edges, mask, g), [0, 4, 6, 3, 9, 0, 0, 0, 0, 0])
        self.assertEqual(advice(logits(encode(w), nodes, edges, mask, g)), 4)

    def test_permutation_and_padding(self):
        w, nodes, edges, mask, g = fixture()
        order = [4, 1, 3, 5, 0, 2]
        self.assertEqual(
            logits(encode(w), nodes, edges, mask, g),
            logits(encode(w), [nodes[i] for i in order],
                   [[edges[i][j] for j in order] for i in order],
                   [mask[i] for i in order], g),
        )
        nodes[2][0] = 1.0
        with self.assertRaises(ValueError):
            logits(encode(w), nodes, edges, mask, g)

    def test_pack_refuses_wrong_or_nonfinite_payload(self):
        w, nodes, edges, mask, g = fixture()
        for pack in (b"", encode(w)[:-1], encode(w) + b"x", b"BADMAGIC" + encode(w)[8:]):
            with self.assertRaises(ValueError):
                logits(pack, nodes, edges, mask, g)
        for bad in (math.nan, math.inf, 10001):
            with self.assertRaises(ValueError):
                encode([bad] + w[1:])

    def test_invalid_edges_and_empty(self):
        w, nodes, edges, mask, g = fixture()
        edges[0][1] = 1.0
        with self.assertRaises(ValueError):
            logits(encode(w), nodes, edges, mask, g)
        edges[0][1], edges[0][2] = 0.0, 1.0
        with self.assertRaises(ValueError):
            logits(encode(w), nodes, edges, mask, g)
        with self.assertRaises(ValueError):
            logits(encode(w), nodes, edges, [False] * 6, g)

    def test_ties_abstain(self):
        self.assertEqual(advice([0.0] * 10), 0)
        self.assertEqual(advice([0,1,1,0,0,0,0,0,0,0]), 0)
        self.assertEqual(advice([0,1,0,0,0,0,0,0,0,0]), 1)


if __name__ == "__main__":
    unittest.main()
