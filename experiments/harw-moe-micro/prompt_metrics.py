"""Pure scoring interface for prompt-only routing and generated completions.

No network, no model invocation, no tool execution or authorization.
"""
import json


def route_prompt(routes, attention, prompt_length, expected, experts):
    """Score only the literal prompt prefix; never the answer suffix or padding."""
    if (type(prompt_length) is not int or type(experts) is not int or experts <= 0
            or type(expected) is not int or not 0 <= expected < experts
            or len(routes) != len(attention) or not 0 < prompt_length <= len(routes)
            or any(bit != 1 for bit in attention[:prompt_length])):
        raise ValueError('invalid prompt boundary')
    prefix = routes[:prompt_length]
    if any(type(index) is not int or not 0 <= index < experts for index in prefix):
        raise ValueError('invalid expert index')
    counts = [0] * experts
    for index in prefix:
        counts[index] += 1
    return {'correct': counts[expected], 'tokens': prompt_length, 'counts': counts,
            'last_correct': prefix[-1] == expected}


def _unique_object(pairs):
    obj = {}
    for key, value in pairs:
        if key in obj:
            raise ValueError('duplicate key')
        obj[key] = value
    return obj


def exact_completion(text, expected):
    """Compare only a free-generated completion to an external gold tool class."""
    if expected is not None and type(expected) is not str:
        raise ValueError('invalid expected class')
    if type(text) is not str:
        return False
    try:
        answer = json.loads(text, object_pairs_hook=_unique_object)
    except (ValueError, RecursionError):
        return False
    return type(answer) is dict and set(answer) == {'tool'} and answer['tool'] == expected
