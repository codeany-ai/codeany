# Devices, SSH & File Transfers

## Health & Diagnostics

```sh
codeany status --json
codeany doctor --json
```

## Connected Devices & File Transfers

Use `codeany` instead of `scp`, `ssh`, or manual Tailscale commands for paired devices:

```sh
codeany devices --thread <id>
codeany send --thread <id> <device> <local_file> [remote_dest]
codeany fetch --thread <id> <device> <remote_path> [local_dest]
```

- Single file transfer limit is 100 MB (zip directories first).
- `remote_dest` defaults to `~/Downloads/`; end folder paths with `/`.
- Moving files in `ask` mode waits for the user to approve in the CodeAny window.

## Pairing & Device Administration

```sh
codeany invite
codeany pair <authorization_code>
codeany requests
codeany accept <name_or_code>
codeany device state --json
codeany device list --json
codeany device rename <id> <new_name> --json
codeany device revoke <id> --json
codeany device unpair <public_key> --json
codeany device measure --json
```

## SSH Servers

```sh
codeany ssh list --json
codeany ssh add --name "build-box" --host 10.0.0.5 --user ubuntu [--port 22] [--identity ~/.ssh/id_ed25519] --json
codeany ssh test --host 10.0.0.5 --user ubuntu --json
codeany ssh share <server_id> --json
codeany ssh remove <server_id> --json
```
