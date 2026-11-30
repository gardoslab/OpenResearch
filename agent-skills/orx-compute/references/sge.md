# Sun Grid Engine (`--backend sge`)

Use this backend only when the user explicitly requests their Grid Engine
cluster — BU's Shared Computing Cluster (SCC) — or it is the configured
default. `orx` reaches the login node over SSH, stages the committed snapshot,
and submits the fixed command with `qsub`.

```sh
orx exp run <expId> --backend sge
orx exp run <expId> --backend sge --host scc1 --flavor A100:2 --timeout 8h
orx exp run <expId> --backend sge --flavor cpu
```

- `--host` is an alias from `~/.ssh/config`; omit it when a machine-wide SGE
  default host is configured (the host has no per-project setting).
- There is no image flag. The cluster environment — modules, conda, and the
  login profile — is used as-is. Jobs run under a login shell.
- `orx up` records scheduler status and logs while it runs; there is no
  separate process to keep alive. Runs started by an older version are picked
  up by `orx up`.

## `--flavor`

Unlike Slurm, omitting `--flavor` still requests a GPU.

| Form | Meaning |
|---|---|
| omitted | the effective default: this project's `gpus` and `gpuType`, else the machine-wide ones (built-in: 1 GPU) |
| `cpu` | no GPU |
| `2` | 2 GPUs of the effective default type |
| `A100:2` | 2×A100 |
| `L40S` | 1×L40S |
| contains `=` | passed through verbatim as `-l` requests |

The last form is the escape hatch for anything the table cannot express, e.g.
`--flavor 'gpus=1,mem_per_core=8G'`.

Valid `gpu_type` values on SCC: `A100`, `A40`, `A6000`, `H200`, `K2200`,
`K40m`, `L40`, `L40S`, `M2000`, `P100`, `RTX6000`, `RTX6000ada`, `RTX8000`,
`RTXP6000`, `TitanV`, `TitanXp`, `V100`. **There is no H100 — it is H200.**
Not every type is available to every project; `qsub -w v` verifies a job
without submitting it and is the way to check.

## Defaults: built-in, machine-wide, per-project

A launch takes each value from the first of these that sets it:

| Layer | Where it lives | Who changes it |
|---|---|---|
| 1. Command line | `--host`, `--flavor`, `--timeout` on `orx exp run` | the launch |
| 2. **This project's defaults** | saved with the project; shown as `projectOverrides` below | the user, in the app's project settings |
| 3. **Machine-wide defaults** | `$XDG_CONFIG_HOME/openresearch/sge.json`, written by `orx compute configure sge` or the app | the user; every project follows them |
| 4. Built-in | 1×L40S, 16 cores (`-pe omp 16`), 12h (`-l h_rt=12:00:00`), `-P herbdl`, `workDir` `/projectnb/herbdl/workspaces/herb` | orx |

A project sets any of `workDir`, `sccProject`, `pe`, `slots`, `timeLimit`, `gpus`
and `gpuType`, one by one; each one it leaves unset follows the machine-wide
value. `host` and `extraL` are machine-wide only.

**Reading the sge.json file or `orx compute show sge` alone gives the
machine-wide values, which a project may override.** To state what a run in this
project will use, read it from the project:

```sh
orx compute show sge --json     # run from the project's chat or folder
```

- `effective` is what a launch will use: the machine-wide values with this
  project's overrides laid over them. Quote this, not the top-level fields.
- The top-level fields (`sccProject`, `workDir`, …) are the machine-wide values.
- `projectOverrides` lists only what this project sets for itself; a key absent
  from it follows the machine. `{}` means the project overrides nothing.
- `project` names the project the answer is for. Outside any project the output
  has no `effective`, and the machine-wide values are all there is.

`orx compute status --json` reports the same project overrides as `projectSge`.

Do not use `orx compute configure sge` to give one project different values: it
rewrites the machine-wide defaults for every project. The user sets
per-project values in the app's project settings; tell them which field to change.

Run dirs and the source cache live under an absolute `workDir` (the effective
one, plus a per-user leaf), **not `$HOME`** — SCC home directories are quota'd at
10 GB. Two projects with different `workDir`s keep separate run dirs and
caches. The layout is `<workDir>/<user>/.orx/runs/<runId>/` holding `repo/`,
`job.qsub`, `log`, and `exit_code`.

## Caches never go to `$HOME`

Packages, wheels, and model or compile caches must land on the project
filesystem. A single `pip install torch` plus one model download spends most of
a 10 GB home quota, and a few runs wedge the account.

Every generated `job.qsub` already exports the redirects, pointing at
`<workDir>/<user>/.orx/cache`:

`XDG_CACHE_HOME`, `PIP_CACHE_DIR`, `UV_CACHE_DIR`, `PYTHONUSERBASE`, `HF_HOME`,
`TORCH_HOME`, `TRITON_CACHE_DIR`, `TORCHINDUCTOR_CACHE_DIR`, `CUDA_CACHE_PATH`,
`MPLCONFIGDIR`, `CONDA_PKGS_DIRS`, `NUMBA_CACHE_DIR`.

They are defaults, so exporting one in the run command still wins. The caches
are shared across runs on purpose — re-downloading CUDA wheels per job would be
slow and antisocial on a shared filesystem.

When writing experiment code, do not hardcode a path under `~`. A few libraries
ignore the variables above and need an explicit argument — OpenAI CLIP is the
known one, where `clip.load(...)` requires `download_root=` because it hardcodes
`~/.cache/clip`. Anything writing large files itself should use the run
directory or `$TMPDIR` (node-local scratch, cleared when the job ends).

## The second factor is a prerequisite

SCC's sshd requires `publickey,keyboard-interactive`, and ssh `BatchMode=yes`
— which `orx` uses for every background call — cannot answer the second
factor. `orx` instead rides one multiplexed SSH session the user opens.

If a run stalls with an authentication message, the fix is:

```sh
orx ssh connect <host>
```

A plain `ssh <host>` will **not** help: `orx` uses its own private
ControlPath. A 30-day Duo grace per (source IP, login node) means this is
usually needed at most once a month, and a master lost to laptop sleep or a
network change is re-established automatically.

## Status

- The `exit_code` file is the primary truth; it is scheduler-independent.
- `qstat` gives live state.
- `qacct` is an ~11-second escalation, used only when a job leaves the queue
  without an exit code.
- An `Eqw` job is parked and will never run. `orx` reports the `qstat -j`
  error reason — usually a bad project, an unavailable `gpu_type`, or an
  unreachable working directory.

## Not supported yet

Array jobs, MPI parallel environments, and interactive `qrsh` sessions.
