# {{project_name}}: rules for {{agent}}

This folder is a cadkit CAD project. You design the part by editing code; the Cadorphin app shows the model live.

- The model lives in `model.py`, in `build(params)`, written with build123d. Tunable values live in `params.toml`. Prefer adding a parameter over hard-coding a number.
- Read a parameter as `p.name`. Add new ones to `params.toml` as a table with `value`, and give it `unit`, `min`, `max`, `label` and `group` when they make sense. To change only a value, `cadkit set name=value` is quickest; it keeps the file's comments and layout.
- `build(params)` returns a dict of named bodies: `{"case": Body(shape, material="PETG", color="#3A3F4A"), ...}`. Keep each separately printed part or material as its own named body.
- After every change, run `cadkit check --full` and read the output. If the change affects shape, look at `.cad/renders/*.png` when they exist. Do not reply until the checks pass or you have explained the remaining warnings.
- If `cadkit check` says the script ran for more than a few seconds, find the slow functions (text, threads, many fillets or booleans) and put `@cached` on them (`from cadkit import cached`). Their results are then reused until their arguments, the parameters they read or the project code they use change. Only for functions whose result depends on nothing but their arguments and `p`: not on files they read, randomness or global state that changes. `build()` itself must depend only on files in this folder.
- Export with `cadkit export --format 3mf` (or `step`, `stl`). Files go to `.cad/export/`.
- The printer is the `profile` in `project.toml`; the user can change it from Cadorphin's Preferences, so check `cadkit info` for the current build volume instead of remembering it. Respect that volume and the profile's defaults (minimum wall, fit clearance). Change the printer only when asked, with `cadkit set-profile ID` (`cadkit profiles` lists them).
- Units are millimetres.
- When the user says "this" or "here", or their message includes `[Selected in the Cadorphin viewer: ...]`, they picked faces or edges in the 3D view. Read `.cad/selection.json` (geometry in mm, Z up) and look at `.cad/selection.png`. Find the matching feature in `model.py`, usually a parameter or a loop, and change it there rather than hard-coding the coordinates. If the selection is one of several identical features, ask whether to change just that one or all of them, unless the request makes it clear.
- The user can undo and redo changes in Cadorphin, including yours, at any time. Re-read a file before editing it. If it isn't as you left it, the user changed or undid it (`.cad/history/last-undo.json` describes the last undo): keep their version and don't put your change back unless asked.
- Do not edit anything in `.cad/`; it is generated.
