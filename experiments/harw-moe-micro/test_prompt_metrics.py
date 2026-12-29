import unittest
from prompt_metrics import route_prompt, exact_completion


class PromptMetricsTest(unittest.TestCase):
    def test_only_prompt_tokens_count_gold_suffix_and_padding_never_score(self):
        # The two suffix tokens and pad are fabricated distractors, not observed prompt routes.
        routes = [0, 1, 1, 3, 3, 2]
        got = route_prompt(routes, [1, 1, 1, 1, 1, 0], prompt_length=3, expected=1, experts=4)
        self.assertEqual(got, {"correct": 2, "tokens": 3, "counts": [1, 2, 0, 0], "last_correct": True})

    def test_missing_or_invalid_prompt_rejected(self):
        for args in [([0], [1], 0), ([0], [0], 1), ([0], [1], 2), ([4], [1], 1)]:
            with self.assertRaises(ValueError):
                route_prompt(args[0], args[1], args[2], expected=0, experts=4)

    def test_exact_generation_not_teacher_tokens_or_extra_keys(self):
        self.assertTrue(exact_completion('{"tool":"fs.read"}', 'fs.read'))
        self.assertTrue(exact_completion('{"tool":null}', None))
        for bad in ['{"tool":"fs.read", "extra":1}', '{"tool":"fs.read","tool":"fs.read"}',
                    'prefix {"tool":"fs.read"}', '{"tool":null}', '{"tool":1}', '']:
            self.assertFalse(exact_completion(bad, 'fs.read'), bad)


if __name__ == '__main__':
    unittest.main()
