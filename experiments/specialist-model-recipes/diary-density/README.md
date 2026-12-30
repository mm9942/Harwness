# Local Diary density encoder v1

The input is one independently admitted, exact, explicitly role-granted
project Diary day. The host checks both canonical Markdown and structured
JSONL before producing relative counts. Missing, denied, ambiguous or changed
sources are not encoded as empty days. No raw text, timestamps, identifiers,
source permissions, training or durable writes are part of the neural ABI.

Three parallel 8-wide ReLU branches encode row/trigger counts (5 inputs),
append-order trigger transitions (16 inputs) and relative time gaps (5 inputs).
A separate 24-input fusion produces eight features. Each count uses log1p;
each output accumulates in f64. The format is HWDARY01 followed by 432
finite little-endian f32 coefficients (1736 bytes including magic).
The reference uses synthetic coefficients only.

The compiler binds LocalDiaryDensityEncoding on InternalInformation, its own
reviewed diary_density_budget (slots, wall milliseconds, rows and bounded
bytes per source file), and exact format and native interface. The independent
native-local-diary-density CLI feature links the concrete factory, without
opening a Diary or granting runtime access. Engine invocation additionally
requires the actual original Dream owner and source/compute lease.
No default weights or automatic training are supplied.

Run the reference checks:
```sh
python3 -m unittest -v test_diary_density_cpu.py
cargo test --locked --offline -p harw-native-model-bridge --features local-diary-density diary_density_cpu
cargo test --locked --offline -p harw-agent-compiler --test advisory_pack
```
