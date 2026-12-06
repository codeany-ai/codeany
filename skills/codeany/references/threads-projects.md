# Workspaces, Projects, Threads & Agents

All commands below accept `--device <name>` to operate on another connected machine.

## Workspaces & Projects

```sh
codeany workspaces --json
codeany workspace create "<name>" --json
codeany workspace rename <id> "<new_name>" --json
codeany workspace delete <id> --json
codeany workspace add <folder_path> [workspace_id] --json

codeany project list --json
codeany project add <folder_path> [--workspace <id>] --json
codeany project remove <folder_path> [--workspace <id>] --json
codeany project git [folder_path] --json
```

## Coding-Agent Threads

```sh
codeany threads [--all] --json
codeany run [--device <name>] [--project <dir>] [--workspace <id>] [--agent claude|codex|antigravity|pi] [--model <id>] [--effort low|medium|high] [--access full|edit|ask|read_only] [--wait] "<prompt>"
codeany say <thread_id> [--wait] "<message>"
codeany show <thread_id> --json
codeany watch <thread_id> --json
codeany stop <thread_id>
codeany approve <thread_id> <request_id> allow|allow_session|deny --json
codeany thread configure <thread_id> [--model <id>] [--effort <level>] [--access <mode>] [--title "<title>"] --json
codeany thread delete <thread_id> --json
```

## Agents & Usage

```sh
codeany agents list --json
codeany agents models <agent_id> --json
codeany agents test <agent_id> --json
codeany usage [--force] --json
```
