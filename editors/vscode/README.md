# Kestrel for Visual Studio Code

[Kestrel](https://github.com/adeyemiadekunle/kestrel) is a coding agent for any model: Claude, GPT, Gemini, Grok, models on your own computer and others. This extension puts it in a view beside your code.

- Ask about the project, or say what to change. Kestrel reads and edits files, and runs commands.
- See each change in the chat, and choose **Compare** to see it in VS Code.
- Allow or deny what needs your approval.
- Select code and choose **Add the Selection to the Chat** from its menu to ask about it. You can add files and paste images too.
- Change the model and the mode below the message, and go on with earlier chats.
- Type `/` for commands, such as `/undo` and `/review`.

## Set it up

1. [Install Kestrel](https://github.com/adeyemiadekunle/kestrel#install). The extension does not contain it.
2. Run `kestrel` once in a terminal, to choose a model and save its key.
3. Open a folder, and then Kestrel in the bar at the side.

It works on macOS, Linux and Windows, also with WSL, SSH and containers. Install Kestrel where the project is. It does not work in VS Code for the web, as Kestrel is a program.

## Keys

| Key | What it does |
|---|---|
| `Enter` | Sends the message, or lets it wait for the end of the current work |
| `Shift+Enter` | Starts a new line |
| `Escape` | Stops the work |
| `↑` in an empty message | Brings back the last one |

## Settings

| Setting | What it does |
|---|---|
| `kestrel.path` | The full path of the program, if it is not found by itself |
| `kestrel.arguments` | Options for the program, such as `["--mode", "interactive", "--max-cost", "5"]` |
| `kestrel.saveFiles` | Saves the changed files of the project before each message, as Kestrel does not see changes that are not saved. On unless you turn it off |

A project cannot set the first two. Everything else comes from [the settings of Kestrel](https://github.com/adeyemiadekunle/kestrel#settings).

## Privacy

The extension sends nothing itself. Kestrel sends your messages, and what it reads for them, to the model that you chose. [What Kestrel may do](https://github.com/adeyemiadekunle/kestrel#what-kestrel-may-do) tells more.
