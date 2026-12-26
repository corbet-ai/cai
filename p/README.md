# Model Work Kinds (`p`)
Data-only vocabulary of model work kinds for model profiles.
Base entries (`origin = "huggingface"`, 47 kinds) adopt `https://huggingface.co/api/tasks` IDs verbatim.
Extensions (`origin = "ours"`, 10 kinds) cover agent workloads missing upstream, each with a one-line `why`.
File `kinds.toml` holds one `[[kind]]` table per kind with `id`, `label`, `shape`, `modalities_in`, `modalities_out`, and `origin`.
Shapes: `generate` (prompt -> content), `understand` (content -> structured answer), `embed` (content -> vectors), `predict` (numbers -> numbers), `act` (task -> tool work).
Modalities: `text`, `image`, `audio`, `video`, `3d`, `tabular`, `vector`, `number`, `structured`, `action`.
Profile files under `p/kinds/` must refer only to `id` values declared in `p/kinds.toml`.
Validate edits offline with `cargo test` and `proof/run.sh` from the repository root.
Do not invent aliases for Hugging Face tasks; add `origin = "ours"` only when no upstream kind fits.
