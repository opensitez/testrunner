# Contributing to testrunner

## Public domain dedication

We accept new contributions only under [CC0 1.0 Universal](CC0-1.0.txt).
This applies to code, tests, documentation and other material you submit
for inclusion. The project as a whole is distributed under
[GPL version 3 or later](LICENSE).

Each contributor must include this declaration in the pull request or
patch submission, or confirm it in a comment on the pull request.

> I have the authority to submit this contribution. I dedicate my
> contribution to the public domain under CC0 1.0 Universal.

CC0 includes a fallback license where the law limits a public domain
dedication. The dedication covers the rights you hold in your contribution.
If your employer or another party holds those rights, obtain their
authorization before submitting. Leave out third-party material you
cannot dedicate under CC0.

## Submitting a change

Explain what changed, why it matters, and how you tested it. For a bug
fix, include a regression test when possible. Run `cargo test --locked`
before submitting code. For changes to TAP or JUnit XML, also follow
the [report verification instructions](README.md#verify-report-compatibility).
