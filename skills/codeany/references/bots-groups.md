# Bots, Group Chats & Private Peer Messaging

Always use these commands instead of `codeany say` on bot chats or editing `~/.codeany/` directly.

## Private Peer Delegation

```sh
codeany peers [--device <name>]
codeany ask "<bot_or_agent>" --thread <id> --from "<your_name>" [--context "<ctx>"] [--no-wait] "<message>"
```

## Bot Management

```sh
codeany bots list [--device <name>]
codeany bots show "<bot_name_or_id>"
codeany bots create --name "<name>" --description "<desc>" [--instructions "<persona>"] [--agent codex|claude|antigravity] [--model <id>] [--access full|edit|ask|read_only] [--avatar "<emoji>"]
codeany bots update "<bot_name_or_id>" [--name ...] [--description ...] [--instructions ...] [--agent ...] [--model ...] [--access ...] [--avatar ...]
codeany bots delete "<bot_name_or_id>"
codeany bots say "<bot_name_or_id>" "<message>"
codeany bots memory "<bot_name_or_id>"
codeany bots memory "<bot_name_or_id>" set "<new_memory_markdown>"
```

## Group Chats

```sh
codeany groups list [--device <name>]
codeany groups show ["<group_name_or_id>"] [--thread <id>]
codeany groups create --name "<group_name>" --bots "<bot1>,<bot2>" [--description "<desc>"] [--lead "<bot1>"] [--rules "<rules>"]
codeany groups add "<bot_name_or_id>" [--group "<group_name>"] [--thread <id>]
codeany groups remove "<bot_name_or_id>" [--group "<group_name>"] [--thread <id>]
codeany groups update [--group "<group_name>"] [--thread <id>] [--name ...] [--description ...] [--rules ...] [--lead ...]
codeany groups say "<group_name_or_id>" "<message>"
codeany groups stop "<group_name_or_id>"
```
