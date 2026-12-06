# Persistent Terminals & Local/Remote Filesystem

All commands accept `--device <name>` to operate on another connected machine.

## Persistent Terminals (`codeany term`)

```sh
codeany term list --json
codeany term new [--page "<name>"] [--cwd <dir>] [--cmd "<command>"] --json
codeany term split [right|down] [--pane <id>] [--cwd <dir>] [--cmd "<command>"] --json
codeany term send <pane_id> "<text>" [--no-enter] --json
codeany term read [pane_id] [--lines 100] [--raw] --json
codeany term status [--pane <id>] [--kind working|waiting|done|error] [--title "<title>"] "<text>"
codeany term close [pane_id] --json
```

## Filesystem (`codeany fs`)

```sh
codeany fs ls [path] [--all] --json
codeany fs stat <path> --json
codeany fs read <path> [--offset 1] [--limit 200] --json
codeany fs write <path> (--content "<text>" | --stdin) [--append] --json
codeany fs edit <path> --old "<exact_old>" --new "<new_text>" [--all] --json
codeany fs search "<pattern>" [path] [--regex] [--ignore-case] [--limit 50] --json
codeany fs mkdir <path> --json
codeany fs rm <path> [--recursive] --json
```
