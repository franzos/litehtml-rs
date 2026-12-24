# Security Policy

litehtml-rs wraps a C++ HTML/CSS rendering engine and is often pointed at
untrusted input (email HTML, arbitrary web pages), so I take reports about it
seriously. Thanks for taking the time to look.

## Supported versions

This is pre-1.0 software and moves fast. Only the latest tagged release and the
`master` branch get security fixes. There are no backports to older `0.x` tags,
so if you're running an older build, the fix is to upgrade.

| Version        | Supported |
| -------------- | --------- |
| latest release | yes       |
| `master`       | yes       |
| older `0.x`    | no        |

## Reporting a vulnerability

Please report privately, not through a public issue or pull request.

- Email: mail@gofranz.com
- If you use GitHub, you can also open a private advisory via the repository's
  Security tab ("Report a vulnerability").

Useful things to include, as far as you have them:

- what the issue is and the impact you think it has
- the affected version or commit
- steps to reproduce, or a proof of concept (a minimal HTML/CSS input that
  triggers the issue is ideal)
- any logs or backtraces that help me confirm it

## What to expect

I'll acknowledge your report, confirm whether I can reproduce it, and keep you
updated as I work on a fix. Once it's resolved I'm happy to credit you in the
release notes, or keep you anonymous if you'd rather. Please give me a chance to
ship a fix before disclosing publicly.

## Untrusted input

The `vendored` build carries patches against crashes, endless loops and excessive memory use in the engine, and the parser, layout and renderer have fixed limits. Memory still grows with the size of the input: 3.6 MB of plain `<p>` tags peak at 2.7 GB. So:

- limit the size of the HTML and CSS you pass in; 1 MB is plenty for email
- render on a thread with at least 2 MiB of stack (the default for Rust threads, but not for the main thread on Windows)
- if a failed allocation must not take your application down, render in a separate process with a memory limit

`sanitize_html` isn't an XSS sanitizer. Don't rely on it for HTML that a browser will display.

## Scope

The Rust code in this repository (the `litehtml` and `litehtml-sys` crates) is
in scope, including the FFI boundary and the C wrapper. Bugs in upstream
litehtml itself are better reported to
[litehtml/litehtml](https://github.com/litehtml/litehtml), though I do want to
hear about it if such a bug is reachable through how these bindings use it (for
example a crash or memory-safety issue exposed across the safe Rust API).
