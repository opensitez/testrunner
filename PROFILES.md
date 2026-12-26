# Use several test drivers in one repository

Select a configuration with `--profile NAME` on `run`, `summary` or `dashboard`.
Omit it to use the base settings. For example, use Node to run JavaScript
tests and a second profile to check the syntax of the same files.

```json
{
  "protocol": "command",
  "command": ["node", "{file}"],
  "tests": "spec",
  "extensions": ["js"],
  "suites": {"all": "spec"},
  "profiles": {
    "syntax": {"command": ["node", "--check", "{file}"]},
    "ci": {"jobs": 2, "timeout": 120, "results": "ci-reports"}
  }
}
```

```sh
testrunner run all --profile syntax --save
testrunner summary all --profile syntax
testrunner dashboard --profile syntax
testrunner run all --profile ci --json
```

Each profile replaces whole top-level settings. For example, `env` replaces
the entire configured environment map. Set a key to `null` to remove it,
such as `"discovery_command": null` to restore directory scanning.
A profile can switch protocols, drivers, result adapters and discovery in
one step. The selected configuration goes through normal project validation.
CLI flags take precedence. Names support ASCII letters, digits, `_` and `-`.

By default a profile saves reports under the base results directory in a
subdirectory named after the profile. An explicit profile `results` directory
or CLI `--results` selects the exact directory.
