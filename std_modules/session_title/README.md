# Session title middleware

An OMS WebAssembly middleware that suggests short titles for sessions based
on what the conversation is about, rather than just the first message.

## How it works

1. At `model.before_call`, it appends an instruction to the end of the system
   prompt (`model.system.replace`). It carries no current title, so the prompt
   prefix stays static; the model reads the title from its earlier comments.
2. When the title no longer fits, the model may append a hidden Markdown comment
   to its reply:

   ```html
   <!--pragma[@std/session-title] {"title":"Rust build errors"}-->
   ```

3. At `turn.end`, the middleware reads the *final* assistant reply and proposes
   `session.title.set`. Core validates the proposal, writes it to the shared
   session index only when no manual name is set, audits the action, and emits
   `TitleUpdated` if the name changed. Every client reads the same stored
   name.

The comment remains in the reply and transcript: a client hides it when it
renders the reply, but stripping it from the stored answer after streaming
would make the live and settled messages disagree. Invalid, blank, or
oversized titles are ignored. If several valid comments appear in one final
reply, the last wins.

The module is active wherever enabled, except for subagent turns. On the
headless CLI (`oms exec` and `oms -p`), the host omits the built-in default
automatic-title instruction to keep requests smaller. Explicitly configured
parameters still take effect, and a returned title pragma is handled even
without the default instruction. Saved sessions, title metadata and manual
names remain supported. A client that shows a reply must hide the comment
itself.

## Prompt parameter

The instruction appended at `model.before_call` is a MiniJinja template in the
manifest's `prompt` parameter:

```toml
[parameters]
prompt = """
If no earlier assistant reply has a title comment, the session has no title yet. ...
"""
```

`ui_kind` contains the client kind from
`runtime.ui_kind`, such as `"cli"` or `"gui"`, just like in `base_system_prompt`.
It may be `"unknown"` or empty when the client is not known.

No text is prepended outside the template; use this variable and conditionals
to control the entire instruction.
Keep the pragma spelling in the prompt intact: it is how the model returns a
title. Blank prompts or rendered results make it append nothing. Unreadable
parameter tables, invalid templates, and undefined variables emit a warning
and also leave the system prompt unchanged.

## Build and tests

The CLI embeds the checked-in component. After changing its source, use
the [component rebuild instructions](../../core/README.md#embedded-modules)
with `name=session_title`. Run the module tests from the repository root.

```sh
cargo test --manifest-path std_modules/session_title/Cargo.toml
```

Disable it for one project in `<project>/.sakana/config.toml`:

```toml
[runtime.middleware.modules]
"@std/session-title" = false
```

The manifest permits `model.system.replace` and `session.title.set` only. The
latter is a permission-checked, audited `turn.end` action; there is no
privileged title-setting WIT import. The Rust/WASI guest needs `links.wasi`
to start but does not open files or sockets.
