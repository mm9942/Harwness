"""Offline evaluation of the existing sparse-layer pilot, NOT a new training run.

Load only owner-reviewed local bytes. Never query network, modify weights,
call tools or grant authority. The historical upcycle receipt is unchanged.
"""
import argparse
import hashlib
import json
import os
import time
from pathlib import Path

os.environ.update(HF_HUB_OFFLINE='1', TRANSFORMERS_OFFLINE='1',
                  HF_HUB_DISABLE_TELEMETRY='1', HF_HUB_DISABLE_IMPLICIT_TOKEN='1',
                  TOKENIZERS_PARALLELISM='false')
os.umask(0o077)

from prompt_metrics import classify_completion, summarize_completions, route_prompt
from legacy_coverage import load_legacy_coverage, select_cases


def digest(path):
    if not path.is_file() or path.is_symlink():
        raise ValueError(f'not a regular reviewed file: {path.name}')
    with path.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def check_pin(path, expected):
    if digest(path) != expected:
        raise ValueError(f'pin mismatch: {path.name}')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for key in ('snapshot', 'manifest', 'corpus', 'layer', 'out'):
        parser.add_argument('--' + key, type=Path, required=True)
    for key in ('manifest-sha', 'corpus-sha', 'layer-sha'):
        parser.add_argument('--' + key, required=True)
    parser.add_argument('--partition', choices=('legacy-diagnostic', 'legacy-holdout', 'unused-same-family'), required=True)
    parser.add_argument('--max-new-tokens', type=int, default=32)
    args = parser.parse_args()
    if not 1 <= args.max_new_tokens <= 48 or args.out.exists() or args.out.is_symlink():
        raise ValueError('bounded generation and fresh private output required')
    # Validate all external bytes before importing the model runtime.
    for path, expected in ((args.manifest, args.manifest_sha), (args.corpus, args.corpus_sha), (args.layer, args.layer_sha)):
        check_pin(path, expected)
    if not args.snapshot.is_dir() or args.snapshot.is_symlink():
        raise ValueError('reviewed flat snapshot directory required')
    manifest = json.loads(args.manifest.read_text())
    files = list(args.snapshot.iterdir())
    actual = {f.name: digest(f) for f in files}
    if actual != manifest['files']:
        raise ValueError('snapshot manifest mismatch')

    corpus, pinned_groups, coverage = load_legacy_coverage(args.corpus, Path(__file__).with_name("upcycle.py"))
    import torch
    import transformers
    from transformers import AutoModelForCausalLM, AutoTokenizer
    from safetensors.torch import load_file
    # The existing pilot remains byte-for-byte unchanged and supplies the same layer ABI.
    from upcycle import REPO, REV, LAYER, EXPERTS, GROUPS, SparseFFN
    if manifest['repo'] != REPO or manifest['revision'] != REV:
        raise ValueError('base identity mismatch')
    if GROUPS != pinned_groups:
        raise ValueError('legacy group mapping mismatch')
    cases = select_cases(corpus, GROUPS, args.partition)
    allowed_tools = set(GROUPS) - {'none'}

    if not cases or len(cases) > 24 or any(not isinstance(text, str) or not text for _, _, text in cases):
        raise ValueError('invalid bounded diagnostic')

    torch.set_num_threads(3)
    torch.set_num_interop_threads(1)
    torch.manual_seed(29)
    tok = AutoTokenizer.from_pretrained(args.snapshot, local_files_only=True, trust_remote_code=False)
    model = AutoModelForCausalLM.from_pretrained(args.snapshot, local_files_only=True,
                                                trust_remote_code=False, use_safetensors=True,
                                                dtype=torch.float32).eval()
    if model.config.hidden_size != 576 or model.config.num_hidden_layers != 30:
        raise ValueError('base architecture mismatch')
    for p in model.parameters():
        p.requires_grad_(False)
    layer = model.model.layers[LAYER]
    dense = layer.mlp
    # Each input contains only the original prompt, never gold JSON or EOS suffix from the answer.
    encoded = [tok.encode('Request: ' + text + '\nAdvisory next tool: ', add_special_tokens=True) for _, _, text in cases]
    if any(not ids or len(ids) + args.max_new_tokens > 512 for ids in encoded):
        raise ValueError('prompt/token budget exceeded')
    pad = tok.pad_token_id if tok.pad_token_id is not None else tok.eos_token_id

    def evaluate(sparse=None):
        rows = []
        with torch.inference_mode():
            for ordinal, ((tool, row, _), tokens) in enumerate(zip(cases, encoded)):
                x = torch.tensor([tokens], dtype=torch.long)
                attention = torch.ones_like(x)
                route = None
                if sparse is not None:
                    if sparse.teacher is not None:
                        raise ValueError('teacher routes are forbidden in evaluation')
                    model(input_ids=x, attention_mask=attention, use_cache=False)
                    prompt_routes = sparse.route_logits.argmax(-1)[0].tolist()
                    route = route_prompt(prompt_routes, attention[0].tolist(), len(tokens), GROUPS[tool], EXPERTS)
                start = time.perf_counter()
                output = model.generate(input_ids=x, attention_mask=attention, do_sample=False,
                                        max_new_tokens=args.max_new_tokens, pad_token_id=pad,
                                        use_cache=False)
                elapsed = time.perf_counter() - start
                completion = output[0, len(tokens):]
                text = tok.decode(completion, skip_special_tokens=True)
                # Gold class is read only after the actual model prediction.
                category = classify_completion(text, None if tool == 'none' else tool, allowed_tools)
                exact = category in ('correct_tool', 'correct_abstention')
                rows.append({'case': ordinal, 'corpus_row': row, 'expected_tool': tool,
                             'exact': exact, 'completion_category': category, 'prompt_tokens': len(tokens),
                             'generated_tokens': int(completion.numel()), 'generation_seconds': elapsed,
                             'completion_sha256': hashlib.sha256(text.encode()).hexdigest(),
                             'prompt_route': route})
        return rows

    base_rows = evaluate()
    sparse = SparseFFN(dense, model.config.hidden_size)
    sparse.load_state_dict(load_file(str(args.layer)), strict=True)
    sparse.teacher = None
    layer.mlp = sparse.eval()
    for p in sparse.parameters():
        p.requires_grad_(False)
    sparse_rows = evaluate(sparse)
    routes = [r['prompt_route'] for r in sparse_rows]
    result = {'schema': 'harwness.moe.prompt-only-diagnostic.v2',
              'base': REPO, 'revision': REV, 'partition': args.partition, 'cases': len(cases),
              'manifest_sha256': args.manifest_sha, 'corpus_sha256': args.corpus_sha,
              'layer_sha256': args.layer_sha, 'torch': torch.__version__,
              'transformers': transformers.__version__, 'device': 'cpu', 'training': False,
              'dense_exact': sum(r['exact'] for r in base_rows),
              'sparse_exact': sum(r['exact'] for r in sparse_rows),
              'prompt_route_correct': sum(r['correct'] for r in routes),
              'prompt_route_tokens': sum(r['tokens'] for r in routes),
              'last_prompt_route_correct': sum(r['last_correct'] for r in routes),
              'prompt_expert_counts': [sum(r['counts'][i] for r in routes) for i in range(EXPERTS)],
              'sampling_coverage': coverage,
              'dense_slices': summarize_completions(base_rows, set(coverage['gradient_labels'])),
              'sparse_slices': summarize_completions(sparse_rows, set(coverage['gradient_labels'])),
              'dense_rows': base_rows, 'sparse_rows': sparse_rows,
              'quality_claim': False,
              'limitations': 'Same public synthetic tool families; author-visible legacy or unused same-family rows, not independent task-family holdout. No actual tool execution, host assignment, authorization, semantic evidence or product proof.'}
    # Exclusive create, private mode, no weight output, no automatic retry.
    with args.out.open('x') as stream:
        json.dump(result, stream, indent=2)
        stream.write('\n')
    print(json.dumps({k: v for k, v in result.items() if not k.endswith('_rows')}))


if __name__ == '__main__':
    main()
