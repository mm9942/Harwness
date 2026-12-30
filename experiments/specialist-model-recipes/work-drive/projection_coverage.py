"""Static information-loss audit of a pinned WorkDrive v1 fixture adapter.

No Rust execution, no model call, no product or historical-run receipt.
"""
import hashlib
import json
import re
from collections import Counter, defaultdict
from pathlib import Path

CASES_SHA = 'f7fbc044d5e26a89de130164988793f783866d25771d49232e42cb47333c8fc7'
DRIVER_SHA = 'eea882a5cbf62f4306c5a3a3c563ff98e5981ca4e74f9d927be1f5f371fc3c42'

# The parser is deliberately limited to the exact pinned, audited fixture
# syntax, not a general Rust parser. A changed source requires a new audit.
STRING = r'"(?:[^"\\]|\\.)*"'
CASE = re.compile(
    r'\s*case!\(\s*(?P<id>' + STRING + r'),\s*(?P<slice>\w+),\s*'
    r'(?P<intent>' + STRING + r'),\s*(?P<observations>' + STRING + r'),\s*'
    r'(?P<pin>\d+),\s*(?P<revision>\d+),\s*\[(?P<tasks>.*?)\],\s*'
    r'(?P<check>\w+),\s*(?P<worker>\w+),\s*'
    r'(?P<action>\w+(?:\(\d+\))?),\s*(?P<claim>\w+),\s*\[(?P<permitted>.*?)\]\s*\),',
    re.S,
)


def pinned(path, expected, label):
    data = path.read_bytes()
    if hashlib.sha256(data).hexdigest() != expected:
        raise ValueError(f'{label} pin mismatch')
    return data.decode('utf-8')


def maximum(groups, keys, feasible):
    """Generous deterministic upper bound, not a way to choose actions."""
    return sum(max(Counter(tuple(row[key] for key in keys)
                           for row in group if feasible(row)).values(), default=0)
               for group in groups)


def audit(cases_path, driver_path):
    source = pinned(cases_path, CASES_SHA, 'cases')
    pinned(driver_path, DRIVER_SHA, 'driver')
    body = source.split('pub static CASES: &[Case] = &[', 1)[1]
    matches = list(CASE.finditer(body))
    if len(matches) != 24 or CASE.sub('', body).strip() != '];':
        raise ValueError('unexpected pinned case syntax')
    rows = [match.groupdict() for match in matches]
    for row in rows:
        row['id'] = json.loads(row['id'])
    if len({r['id'] for r in rows}) != len(rows):
        raise ValueError('duplicate fixture ID')
    # driver.rs:50–147 constructs fixed timestamps, one slot, Goal/Plan,
    # synthetic evidence, check and worker states from these fields only.
    # All other runtime state is fixed; observations never cross the boundary.
    fields = ('intent', 'pin', 'revision', 'tasks', 'check', 'worker')
    groups = defaultdict(list)
    for row in rows:
        groups[tuple(row[field] for field in fields)].append(row)
    projected = list(groups.values())
    # driver.rs:150–183 supports no Abstain projection and no Refuted claim;
    # Supported is emitted only in the presence of ProposeAchieved.
    action_possible = lambda r: r['action'] != 'Abstain'
    joint_possible = lambda r: action_possible(r) and r['claim'] == (
        'Supported' if r['action'] == 'ProposeAchieved' else 'Unknown')
    return {
        'schema': 'harw.work-drive-v1.projection-coverage/v1',
        'cases_sha256': CASES_SHA, 'driver_sha256': DRIVER_SHA,
        'case_count': len(rows), 'excluded_observation_fields': ['observations'],
        'projected_fields': list(fields),
        'gold_claims': dict(sorted(Counter(r['claim'] for r in rows).items())),
        'required_abstentions': sum(r['action'] == 'Abstain' for r in rows),
        'proxy_claim_ceiling': maximum(projected, ('claim',), lambda r: r['claim'] != 'Refuted'),
        'structural_action_ceiling': maximum(projected, ('action',), action_possible),
        'strict_joint_ceiling': maximum(projected, ('action', 'claim'), joint_possible),
        'action_conflicting_groups': [[r['id'] for r in g] for g in projected
                                      if len({r['action'] for r in g}) > 1],
        'driver_executed': False,
        'model_executed': False,
        'quality_claim': False,
        'limitations': 'Upper bounds over visible fields and output vocabulary, '
                       'not performance estimates or independent held-out evidence.',
    }


if __name__ == '__main__':
    root = Path(__file__).parent
    print(json.dumps(audit(root / 'cases.rs', root / 'driver.rs'), indent=2))
