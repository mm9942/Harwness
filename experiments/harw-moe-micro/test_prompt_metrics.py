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

class LegacyCoverageTest(unittest.TestCase):
    def test_pinned_gradient_coverage_and_partition_counts(self):
        from pathlib import Path
        from legacy_coverage import load_legacy_coverage, select_cases
        root = Path(__file__).parent
        corpus, groups, report = load_legacy_coverage(root / 'corpus.json', root / 'upcycle.py')
        self.assertEqual(report['gradient_rows'], 12)
        self.assertEqual(report['gradient_labels'], ['fs.read', 'git.status', 'job.status', 'skills.search'])
        self.assertEqual(report['partitions']['legacy-diagnostic']['seen_label_rows'], 8)
        self.assertEqual(report['partitions']['legacy-diagnostic']['unseen_label_rows'], 0)
        self.assertEqual(report['partitions']['legacy-holdout']['seen_label_rows'], 8)
        self.assertEqual(report['partitions']['legacy-holdout']['unseen_label_rows'], 16)
        self.assertEqual(report['partitions']['legacy-holdout']['null_rows'], 2)
        self.assertEqual(report['partitions']['legacy-diagnostic']['first_label_per_group_oracle_exact'], 8)
        self.assertEqual(report['partitions']['legacy-holdout']['first_label_per_group_oracle_exact'], 8)
        self.assertEqual(report['evaluated_language'], 'en')
        self.assertEqual(len(select_cases(corpus, groups, 'legacy-holdout')), 24)

    def test_output_categories_and_slice_counts(self):
        from prompt_metrics import classify_completion, summarize_completions
        allowed = {'fs.read', 'fs.list'}
        examples = [
            ('{"tool":"fs.read"}', 'fs.read', 'correct_tool'),
            ('{"tool":"fs.list"}', 'fs.read', 'wrong_tool'),
            ('{"tool":null}', 'fs.read', 'wrong_abstention'),
            ('{"tool":null}', None, 'correct_abstention'),
            ('{"tool":"fs.read"}', None, 'wrong_tool'),
            ('{"tool":"unknown"}', 'fs.read', 'invalid'),
            ('{"tool":"fs.read","tool":"fs.read"}', 'fs.read', 'invalid'),
        ]
        rows = []
        for raw, gold, expected in examples:
            got = classify_completion(raw, gold, allowed)
            self.assertEqual(got, expected)
            rows.append({'expected_tool': 'none' if gold is None else gold, 'completion_category': got})
        summary = summarize_completions(rows, {'fs.read'})
        self.assertEqual(summary['seen_label']['cases'], 5)
        self.assertEqual(summary['unseen_label']['cases'], 2)
        self.assertEqual(summary['null_target']['correct_abstention'], 1)
        self.assertEqual(summary['all']['invalid'], 2)
        self.assertEqual(summary['all']['exact'], 2)

    def test_coverage_refuses_unpinned_corpus(self):
        import tempfile
        from pathlib import Path
        from legacy_coverage import load_legacy_coverage
        root = Path(__file__).parent
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / 'corpus.json'
            path.write_text('{}')
            with self.assertRaisesRegex(ValueError, 'corpus pin'):
                load_legacy_coverage(path, root / 'upcycle.py')


if __name__ == '__main__':
    unittest.main()
