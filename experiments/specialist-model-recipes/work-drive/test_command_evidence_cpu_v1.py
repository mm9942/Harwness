import math
import unittest
from command_evidence_cpu_v1 import COUNT, MAGIC, encode, project, embed


def weights():
    w = [0.0] * COUNT
    # Current supports count → current[0]; prior contradicts count → prior[0].
    w[1] = 2
    w[120 + 2] = 3
    # Current and prior encodings deliberately interact with kind in fusion.
    w[240 + 1], w[240 + 9], w[240 + 18] = 1, 1, 5
    # Availability and lack of records are distinct masks.
    w[15 + 14] = 1
    w[120 + 15 + 11] = 1
    return w


class CommandEvidenceCpu(unittest.TestCase):
    def test_explicit_revision_channels(self):
        pack = encode(weights())
        # Counts support, contradiction, process success, failure, truncated, unavailable.
        current = [1, 0, 0, 1, 0, 2]
        prior = [0, 2, 1, 1, 0, 0]
        self.assertEqual(len(pack), len(MAGIC) + COUNT * 4)
        now, before, fused = embed(pack, [(1, current, prior)])[0]
        self.assertEqual(now, [2, 0, 0, 0, 0, 0, 0, 0])
        self.assertEqual(before, [6, 0, 0, 0, 0, 0, 0, 0])
        self.assertEqual(fused, [13, 0, 0, 0, 0, 0, 0, 0])
        self.assertNotEqual(embed(pack, [(1, prior, current)])[0], (now, before, fused))
        self.assertEqual(embed(pack, [(0, current, prior)])[0][2][0], 8)

    def test_missing_and_unavailable_have_different_masks(self):
        self.assertEqual(project([0,0,0,0,0,0])[6:], [1,0,0,0,1,0,0,0])
        self.assertEqual(project([0,0,0,0,0,2])[6:], [1,0,0,0,0,0,0,1])
        a = embed(encode(weights()), [(0, [0,0,0,0,0,0], [0,0,0,0,0,0])])[0]
        b = embed(encode(weights()), [(0, [0,0,0,0,0,1], [0,0,0,0,0,0])])[0]
        self.assertNotEqual(a[0], b[0])

    def test_conflict_and_partial_are_independent(self):
        self.assertEqual(project([1,1,1,1,0,1])[6:], [0,0,0,1,0,0,1,0])
        self.assertEqual(project([1,1,1,1,0,0])[6:], [0,0,0,1,0,1,0,0])

    def test_invalid_inputs_and_weights(self):
        for bad in ([1,0,0,0,0,0], [1,0,1,0,2,0], [-1,0,0,0,0,0], [0,0,0,0,0,4097]):
            with self.assertRaises(ValueError):
                project(bad)
        for bad in (math.inf, math.nan, 10001):
            with self.assertRaises(ValueError):
                encode([bad] + weights()[1:])
        for malformed in (encode(weights())[:-1], encode(weights())+b'x', b"BADMAGIC"+encode(weights())[8:]):
            with self.assertRaises(ValueError):
                embed(malformed, [])
        with self.assertRaises(ValueError):
            embed(encode(weights()), [(0, [0,0,0,0,0,5], [0,0,0,0,0,5])]*513)
        with self.assertRaises(ValueError):
            embed(encode(weights()), [(0, [0,0,0,0,0,4096], [0,0,0,0,0,1])])

    def test_empty_is_not_an_embedding_of_success(self):
        self.assertEqual(embed(encode(weights()), []), [])


if __name__ == "__main__":
    unittest.main()
