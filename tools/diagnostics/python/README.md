# ty: single-file Python type diagnostics

Stage the verified Astral ty 1.5.0 wheel for the native OS/architecture with
`../rust_web_go_stage.py`. It extracts the actual `ty` executable, not a
Python command, venv wrapper or installer. The fixed `ty server` invocation
uses embedded typeshed, `untrustedWorkspace=true`, and `experimental.useUv=off`.
No workspace Python interpreter or uv command runs. The scope is one `.py`
or `.pyi` document plus built-in library types; project dependencies and
configuration are not loaded. The CLI fixture introduces and fixes an actual
incompatible annotated assignment, without invoking Python on user code.
