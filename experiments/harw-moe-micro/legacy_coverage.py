"""Static coverage of the exact historical sparse-upcycle pilot; no model imports."""
import ast
import hashlib
import json
from pathlib import Path

SOURCE_SHA = '1f471fa9131f5da231f200c34bac73421406072fa99c854ae0e6bd54580d0083'
CORPUS_SHA = '6d5dbb7ba7ac89f130c13cc7962c67d2c6864678bad440759066667adc06ec01'
PARTITIONS = ('legacy-diagnostic', 'legacy-holdout', 'unused-same-family')


def select_cases(corpus, groups, partition):
    if partition not in PARTITIONS:
        raise ValueError('unknown diagnostic partition')
    offsets = (6, 7) if partition == 'unused-same-family' else (4, 5)
    rows = [(tool, i, examples[i][0]) for tool, examples in corpus.items() for i in offsets]
    if partition == 'legacy-diagnostic':
        return [row for group in sorted(set(groups.values()))
                for row in [v for v in rows if groups[v[0]] == group][:2]]
    return rows


def load_legacy_coverage(corpus_path, source_path):
    """Replay the fixed sampling schedule only for the exact audited source/corpus."""
    source = source_path.read_bytes()
    raw = corpus_path.read_bytes()
    if hashlib.sha256(source).hexdigest() != SOURCE_SHA:
        raise ValueError('legacy source pin mismatch')
    if hashlib.sha256(raw).hexdigest() != CORPUS_SHA:
        raise ValueError('legacy corpus pin mismatch')
    groups = next(ast.literal_eval(node.value) for node in ast.parse(source).body
                  if isinstance(node, ast.Assign)
                  and any(isinstance(t, ast.Name) and t.id == 'GROUPS' for t in node.targets))
    corpus = json.loads(raw)
    # upcycle.py:66–104: four candidate rows per label, bucket insertion order,
    # then indices 0,1,2 from every group. No dynamic code or weights are loaded.
    buckets = {g: [(tool, i) for tool in corpus if groups[tool] == g for i in range(4)]
               for g in sorted(set(groups.values()))}
    updates = [buckets[g][step] for step in range(3) for g in buckets]
    first = {g: rows[0][0] for g, rows in buckets.items()}
    learned = {tool for tool, _ in updates}
    partitions = {}
    for partition in PARTITIONS:
        cases = select_cases(corpus, groups, partition)
        partitions[partition] = {
            'rows': len(cases),
            'seen_label_rows': sum(tool in learned for tool, _, _ in cases),
            'unseen_label_rows': sum(tool not in learned for tool, _, _ in cases),
            'null_rows': sum(tool == 'none' for tool, _, _ in cases),
            'first_label_per_group_oracle_exact': sum(tool == first[groups[tool]] for tool, _, _ in cases),
            'per_label': {tool: sum(row[0] == tool for row in cases) for tool in corpus},
        }
    report = {
        'schema': 'harwness.moe.legacy-sampling-coverage.v1',
        'source_sha256': SOURCE_SHA, 'corpus_sha256': CORPUS_SHA,
        'gradient_rows': len(updates), 'gradient_labels': sorted(learned),
        'gradient_per_label': {tool: sum(row[0] == tool for row in updates) for tool in corpus},
        'stored_languages': ['en', 'de', 'es'], 'evaluated_language': 'en',
        'partitions': partitions, 'independent_holdout': False,
        'model_loaded': False,
    }
    return corpus, groups, report


if __name__ == '__main__':
    root = Path(__file__).parent
    print(json.dumps(load_legacy_coverage(root / 'corpus.json', root / 'upcycle.py')[2], indent=2))
