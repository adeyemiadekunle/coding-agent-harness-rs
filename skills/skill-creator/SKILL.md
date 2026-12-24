---
name: skill-creator
description: Create or improve a skill (SKILL.md), when the user wants the agent to remember how a kind of task is done
tags: [skill, SKILL.md, workflow, instructions]
---
# Creating skills

A skill is a folder with a `SKILL.md`. The agent always sees the name and description, and reads the rest only when a task matches.

1. **Find out how the task is really done.** Use what happened in this conversation, the project's docs and scripts, and past commits. Ask the user only about what you cannot find.
2. **Choose the place.** For this project: `.kestrel/skills/<name>/`, which can be committed for the team. For all of the user's projects: `kestrel skill new <name> --global` creates the folder and prints where it is.
3. **Create it** with `kestrel skill new <name> --description "..."`, or write the file yourself:

```markdown
---
name: database-migrations
description: Write and check database migrations in this project. Use when a table, column or index changes
---
# Database migrations

1. Create the file with `make migration name=<what_changes>`.
2. ...
```

4. **Write the description for finding it.** Say what it does and when to use it, in words the user would use. It is all the agent sees when deciding.
5. **Write the steps** as short instructions: exact commands, paths, how to check the result, and the mistakes people make. Give the reason where a rule looks odd. Leave out what any good developer knows.
6. **Keep `SKILL.md` under about 200 lines.** Put long material in `references/` and programs in `scripts/`, and say in the steps when to read or run them.
7. **Try it** on a real example, following only what is written, and correct what was missing.

Optional settings between the `---` lines: `allowed-tools: [task_plan]` loads tools with the skill, `globs: ["**/*.sql"]` and `triggers: ["migration"]` load it by themselves, and `disable-model-invocation: true` leaves it to the user to start it with `/<name>`.

A skill with the same name as a built-in one replaces it. Never put passwords or keys in a skill.
