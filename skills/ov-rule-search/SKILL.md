---
name: ov-rule-search
description: >-
  Query compiled team architectural and compliance rules in OpenViking with
  `ov-agy rule-search` before modifying unfamiliar modules, public APIs,
  security boundaries, or infrastructure configurations.
---

# OpenViking Architectural Rule Search (`ov-rule-search`)

Before modifying unfamiliar modules, cross-service contracts, database schemas, or security-sensitive code, query OpenViking's compiled Rules library so hidden team constraints are honored upfront.

## Workflow

1. **Construct a Concrete Task Context**:
   - Summarize:
     - **Goal**: What the user asked to build, refactor, or fix.
     - **Target Scope**: Module paths, APIs, services, or config files you plan to touch.
     - **Planned Actions**: Concrete changes (e.g., adding a dependency, changing wire serialization, altering auth middleware).
     - **Known Facts & Open Unknowns**: Include verified repository facts without guessing unobserved state.
   - Include the facts that could trigger a Rule or one of its exceptions. Leave credentials out.
2. **Run the Search**:
   - The plugin root is two directories above this `SKILL.md`; an installed plugin lives at `~/.gemini/config/plugins/openviking`. Pass the task context on stdin through a quoted heredoc, so the shell leaves `$`, backticks and quotes in it alone:

     ```bash
     "$HOME/.gemini/config/plugins/openviking/scripts/ov-agy" rule-search --cwd "$PWD" <<'OV_RULE_SEARCH_TASK_END'
     Goal: …
     Target scope: …
     Planned actions: …
     Known facts and open unknowns: …
     OV_RULE_SEARCH_TASK_END
     ```

   - The heredoc ends at the first line that is exactly `OV_RULE_SEARCH_TASK_END`, and the shell runs every line after it as a command. Never let a line of the task be that word alone; quote such a line or pick another delimiter, used at both ends.

   - The command uses the plugin's own server and credentials, so no key goes on the command line. `--threshold <0..1>` sets how likely a Rule must be to apply (the server uses `0.65`); `--json` prints the server's whole result instead of the text below.
   - OpenViking 0.5.10 removed the MCP `rule_search` tool; on an older server that still lists it, calling it with the same `task_context` gives the same Rules. Do **not** substitute generic `find` or `search`: compiled Rules carry structured `applies_when` and `exception` predicates.
3. **Evaluate Applicability Independently**:
   - Returned Rules are constraints, not evidence that an unobserved applicability condition is true. Do not leave facts out of the task context to steer which Rules come back.
   - Inspect every returned Rule:
     - Empty `applies_when` means the Rule applies unconditionally unless its `exception` holds.
     - Non-empty `applies_when` applies only when concrete facts in the current task satisfy that condition.
4. **Check the Delivery Before Relying on the Result**:
   - The output is the server's rendering of the Rules, then a `Delivery:` line, plus `Judge:` and `Warning:` lines when the server sets them. `Delivery: complete` means the matched Rules were delivered whole, not that the whole library was searched; an empty result is not a compliance verdict.
   - `Delivery: incomplete` lists the URIs of the Rules the text lacks. `read` each, in bounded sections, before acting. Do not repeat an identical oversized search, and do not treat the delivered subset as a complete check. If the remaining Rules cannot be retrieved, report the incomplete check and pause the action.
   - `Judge: pass` with a `Warning` means the server could not judge applicability: every candidate came back with probability 1.0, so check each Rule's `applies_when` and `exception` yourself.
   - `Warning: rule library is empty` means no Rules have been compiled for this user yet. Say that no team Rules exist to check against; do not report the task as compliant. The user can fill the library with `ov compile rules --from <resource URI>` or `--instruction "<rule>"` (server and `ov` CLI 0.6.0 or later); name the command but do not run it yourself, because it costs calls of the server's language model.
   - A failed search is not "no Rules apply". Exit status 2 means input the server would refuse (an empty context, one over 64,000 characters, or a threshold outside 0 to 1): fix it and run again. Exit status 1 means the search did not run, and stderr says why: an unreachable server, rejected credentials (run the `ov-doctor` skill), or a server without rule search. Report that compiled Rule verification could not run instead of substituting `find` or `search`.
5. **Re-check on Scope Shift**:
   - Search again if your implementation plan expands into a new subsystem, external protocol, or deployment configuration.
   - After `/compact`, earlier Rule results may be gone from the context: search again for the current task.
