"""Future offline pilot only. Never invoke on production or real session data."""
import argparse
import hashlib
import os
from pathlib import Path
import random

from cycle import CFG, ROOT, ROLES, canon, decode, digest, prompt, rows, score

R = CFG["recipe"]
PROFILES = CFG["profiles"]

def check(ok, reason):
    if not ok:
        raise ValueError(reason)

def sha(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()

def inventory(path):
    check(path.is_dir() and not path.is_symlink(), "isolated local directory required")
    files = sorted(path.iterdir())
    check(files and all(p.is_file() and not p.is_symlink() and p.suffix in
                        {".json", ".safetensors", ".txt", ".jinja", ".md"}
                        for p in files), "only flat, reviewed model artifacts")
    check(any(p.suffix == ".safetensors" for p in files), "safetensors required")
    return {p.name: sha(p) for p in files}

def approved(path, expected):
    raw = path.read_bytes()
    check(hashlib.sha256(raw).hexdigest() == expected, "owner manifest digest mismatch")
    return decode(raw.decode("utf-8"))

def consensus(data, vote_file, expected):
    # No teacher generation here. A reviewed bundle contains two full prediction sets.
    # Reject anything outside the synthetic train split, including development rows.
    bundle = approved(vote_file, expected)
    check(set(bundle) == {"micro", "control"}, "expected both teacher groups")
    keep = {r["id"] for r in data}
    for teacher, packet in bundle.items():
        check(set(packet) == {"revision", "predictions"}
              and packet["revision"] == PROFILES[teacher]["revision"], "teacher revision")
        votes = packet["predictions"]
        check(type(votes) is dict and set(votes) == {r["id"] for r in data}, "teacher IDs")
        for r in data:
            if canon(votes[r["id"]]) != canon(r["target"]):
                keep.discard(r["id"])
    subset = [r for r in data if r["id"] in keep]
    check({r["phase"] for r in subset} == set(ROLES), "incomplete consensus")
    return subset

def get_cli():
    p = argparse.ArgumentParser()
    p.add_argument("op", choices=["train", "dev", "test"])
    p.add_argument("profile", choices=["micro", "student", "control"])
    p.add_argument("role", choices=["all", *ROLES])
    p.add_argument("snapshot", type=Path)
    p.add_argument("manifest", type=Path)
    p.add_argument("manifest_sha256")
    p.add_argument("out", type=Path)
    p.add_argument("--adapter", type=Path)
    p.add_argument("--adapter-sha256")
    p.add_argument("--votes", type=Path)
    p.add_argument("--votes-sha256")
    p.add_argument("--approved-local-pilot", action="store_true", required=True)
    return p.parse_args()

def run(a):
    os.umask(0o077)
    os.environ.update(HF_HUB_OFFLINE="1", TRANSFORMERS_OFFLINE="1",
                      HF_HUB_DISABLE_TELEMETRY="1", HF_HUB_DISABLE_IMPLICIT_TOKEN="1",
                      TOKENIZERS_PARALLELISM="false")
    train = a.op == "train"
    check((a.profile == "micro") == (a.role != "all"), "micro takes one phase, others all")
    check(a.profile != "control" or not (train or a.adapter), "baseline only")
    check(bool(a.adapter) == bool(a.adapter_sha256) and not (train and a.adapter), "adapter")
    check(bool(a.votes) == bool(a.votes_sha256) and
          (not a.votes or (train and a.profile == "student")), "train-only votes")
    check(not a.out.exists(), "fresh output required")
    check(R["batch"] == 1 and R["precision"] == "bf16" and R["optimizer"] == "AdamW"
          and R["enable_remote"] is False, "unsupported recipe")
    profile = PROFILES[a.profile]
    manifest = approved(a.manifest, a.manifest_sha256)
    check(manifest == {"repo": profile["repo"], "revision": profile["revision"],
                       "files": inventory(a.snapshot)}, "snapshot mismatch")
    binding = {"profile": a.profile, "role": a.role, "base_manifest": a.manifest_sha256,
               "family": digest(CFG), "source": {f: sha(ROOT / f) for f in
               ["cycle.py", "offline.py", "requirements.txt"]}}
    if a.adapter:
        check(digest(inventory(a.adapter)) == a.adapter_sha256, "adapter set mismatch")
        check(decode((a.adapter / "binding.json").read_text()) == binding, "incompatible adapter")
    data = list(rows(a.op, a.role))
    if a.votes:
        data = consensus(data, a.votes, a.votes_sha256)
    check(len({canon([r["phase"], r["input"]]) for r in data}) == len(data), "duplicate prompt")

    import torch
    import transformers
    import peft
    from importlib.metadata import version
    versions = {}
    for dep in (ROOT / "requirements.txt").read_text().splitlines():
        if "==" in dep:
            name, expected = dep.split("==")
            versions[name] = version(name)
            check(versions[name].split("+")[0] == expected, "dependency mismatch")
    check(torch.cuda.device_count() == 1 and torch.cuda.is_bf16_supported(), "one BF16 CUDA GPU")
    torch.manual_seed(R["seed"])
    tok = transformers.AutoTokenizer.from_pretrained(a.snapshot, local_files_only=True,
                                                      trust_remote_code=False)
    check(tok.eos_token_id is not None, "EOS required")
    model = transformers.AutoModelForCausalLM.from_pretrained(
        a.snapshot, local_files_only=True, trust_remote_code=False, use_safetensors=True,
        dtype=torch.bfloat16, attn_implementation="eager")
    for key, field in {"width": "hidden_size", "layers": "num_hidden_layers",
                       "model_type": "model_type", "vocab": "vocab_size",
                       "heads": "num_attention_heads", "kv": "num_key_value_heads",
                       "context_config": "max_position_embeddings"}.items():
        check(getattr(model.config, field) == profile[key], "unexpected architecture")
    if a.adapter:
        model = peft.PeftModel.from_pretrained(model, str(a.adapter), local_files_only=True,
                                                is_trainable=False)
    if train:
        config = peft.LoraConfig(task_type="CAUSAL_LM", r=R["rank"], lora_alpha=R["alpha"],
                                 lora_dropout=R["dropout"], bias="none", target_modules=R["targets"])
        model = peft.get_peft_model(model, config)
    model.to("cuda")
    receipt = dict(binding, dataset=digest(data), samples=len(data), op=a.op,
                   votes=a.votes_sha256, adapter=a.adapter_sha256, versions=versions,
                   gpu=torch.cuda.get_device_name(), cuda=torch.version.cuda)
    def tokens(text):
        return tok.encode(text, add_special_tokens=False)
    def tensor(seq):
        return torch.tensor([seq], device="cuda", dtype=torch.long)

    a.out.mkdir(mode=0o700)
    if train:
        model.train()
        model.config.use_cache = False
        params = [p for p in model.parameters() if p.requires_grad]
        check(params and all("lora_" in n for n, p in model.named_parameters()
                             if p.requires_grad), "unexpected trainable tensor")
        opt = torch.optim.AdamW(params, lr=R["lr"], weight_decay=R["weight_decay"])
        rng = random.Random(R["seed"])
        steps = 0
        for _ in range(R["epochs"]):
            rng.shuffle(data)
            for i in range(0, len(data), R["accumulate"]):
                check(steps < R["max_steps"], "step budget exceeded")
                batch = data[i:i+R["accumulate"]]
                opt.zero_grad(set_to_none=True)
                for row in batch:
                    x = tokens(prompt(row))
                    y = tokens(canon(row["target"])) + [tok.eos_token_id]
                    check(len(x) + R["max_new"] <= R["max_tokens"]
                          and 1 < len(y) <= R["max_new"], "overlength")
                    loss = model(input_ids=tensor(x+y), labels=tensor([-100]*len(x)+y)).loss
                    check(torch.isfinite(loss).item(), "nonfinite loss")
                    (loss / len(batch)).backward()
                torch.nn.utils.clip_grad_norm_(params, R["clip"], error_if_nonfinite=True)
                opt.step()
                steps += 1
        dest = a.out / "adapter"
        model.save_pretrained(dest, safe_serialization=True, save_embedding_layers=False)
        (dest / "binding.json").write_text(canon(binding))
        receipt.update(steps=steps, adapter=digest(inventory(dest)))
    else:
        model.eval()
        outputs = {}
        generation = transformers.GenerationConfig(max_new_tokens=R["max_new"], do_sample=False,
                        num_beams=1, eos_token_id=tok.eos_token_id, pad_token_id=tok.eos_token_id)
        with torch.inference_mode():
            for row in data:
                x = tokens(prompt(row))
                check(len(x) + R["max_new"] <= R["max_tokens"], "overlength")
                ids = tensor(x)
                seq = model.generate(input_ids=ids, attention_mask=torch.ones_like(ids),
                                     generation_config=generation)[0, len(x):].tolist()
                if seq and seq[-1] == tok.eos_token_id:
                    seq.pop()
                outputs[row["id"]] = tok.decode(seq, skip_special_tokens=False)
        receipt["scores"] = score(data, outputs)
        with (a.out / "predictions.jsonl").open("x") as f:
            for key, text in outputs.items():
                print(canon({"id": key, "completion": text}), file=f)
    receipt["peak_allocated_bytes"] = torch.cuda.max_memory_allocated()
    (a.out / "receipt.json").write_text(canon(receipt) + "\n")

if __name__ == "__main__":
    run(get_cli())
