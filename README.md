# bosbooks

[BosBooks](https://github.com/wesbos/freshbos) from the terminal, for people and for agents. One small program, no Node. This is an independent project, not part of BosBooks.

## Install

With [Rust](https://rustup.rs) installed:

```sh
cargo install --locked --git https://github.com/tommyent/bosbooks-cli
```

Then sign in with a personal access token, which you make in BosBooks under Settings:

```sh
bosbooks login https://books.example.com
bosbooks status
bosbooks audit
bosbooks month-end --month last
```

## Changes you review first

`month-end`, `invoice prepare`, `credits apply`, `reconcile` and `batch` change nothing. They write a plan:

```
$ bosbooks credits apply "Acme" --oldest-first
Apply client credit   (plan 20261225-c57769, ready)

1  Apply credit 0000001 to invoice 0000007 (Acme Inc.)  200.00 USD

What changes:
  outstanding -200.00 USD

Nothing has been changed. To apply it: bosbooks plan apply 20261225-c57769 --approve 5e4b9ac3
```

The code stands for exactly those requests: edit the plan and it no longer fits. When you apply a plan, it

1. checks that every balance it relied on is still the same, and sends nothing if one isn't;
2. writes down each step before sending it;
3. reads the records and the totals again, and says so if they aren't what the plan said.

If the connection drops or the computer sleeps halfway, run `bosbooks plan apply <id>` again. It looks in the books for the steps it isn't sure about and does only what is missing. Single commands (`create`, `update`, `delete`, `do`, `call`) are protected the same way, so running a command again after a timeout doesn't enter a payment twice. When the books can't show whether something happened (an email), it stops and asks you.

| Command | What it plans |
| --- | --- |
| `invoice prepare "Acme" --month last` | A draft invoice from unbilled time and expenses. `--all` for every client |
| `credits apply "Acme"` | Unused credit on open invoices, oldest first. `--all` for every client |
| `reconcile --month 2026-11 --confidence 90` | Bank lines matched to payments and expenses. What fits twice is left for you |
| `month-end --month last` | All three |
| `batch changes.jsonl` | Your own list; `bosbooks batch --help` shows the format |

## The dashboard

`bosbooks dashboard` shows what is owed and what needs attention on one screen. Press `p` on a finding to get the plan that settles it, or `m` for the whole month-end; `[` and `]` change the month. A plan is applied only after you type `yes`, with the same checks and limits as the commands.

## Everything else

```sh
bosbooks list invoices client="Acme" --all -f csv
bosbooks get invoice 12
bosbooks create payments invoice=0000011 amount=50 date=2026-12-01 type="Bank Transfer"
bosbooks do mark_sent invoices 0000012
bosbooks pdf invoice 0000012
bosbooks report profit-loss start=2026-01-01 end=2026-12-31
```

A name or number works wherever an id does. A name that fits two records is refused with both listed, and a typo gets a suggestion, never a guess. `id:12` always means the id.

Every endpoint of the API can be called, found by what you want to do:

```sh
bosbooks find refund a payment
bosbooks describe payments.refund
bosbooks call payments.refund sourceId=8 amount=20
```

`key=value` sends text, `key:=value` sends JSON. A field BosBooks doesn't have is refused, with the nearest one that exists.

## For agents

- Output is JSON when it isn't going to a terminal. `-f table|json|jsonl|csv|ids`, `--fields a,b` and `--full` change it.
- Errors are JSON on stderr: `{"error":{"code","exit","message","hint"}}`.
- Start with `bosbooks find <words>`, then `bosbooks describe <name>`.
- Exit codes: 0 done, 1 other, 2 usage, 3 sign-in, 4 not found or unclear name, 5 refused by a rule, 6 the books changed, 7 server error, 8 no answer.

## Rules

```sh
bosbooks policy --max USD=500 --max EUR=400
bosbooks policy --approval human
bosbooks policy --set-read-only on
```

`--max` caps what one change may move; a change that doesn't say its amount is refused. `--approval human` needs a yes typed at a terminal for every change. Loosening a rule needs one too.

These rules live in a file on your computer, so they stop mistakes, not a program that can edit your files. To make sure an agent can't change anything, give it a read-only token: BosBooks itself then refuses every change. `status`, `audit`, `list`, `get` and `report` work with one.

## Settings

Tokens are kept in the system's keychain. Everything else is in `~/.config/bosbooks`: sign-ins, rules, plans and their records.

| Variable | |
| --- | --- |
| `BOSBOOKS_URL`, `BOSBOOKS_TOKEN` | Use these instead of a saved sign-in |
| `BOSBOOKS_PROFILE` | Which sign-in |
| `BOSBOOKS_READ_ONLY=1` | Refuse every change |
| `BOSBOOKS_HOME` | Another folder for sign-ins and plans |

## Working on it

```sh
cargo test                                            # needs no server
tools/gen-catalog.sh <a BosBooks checkout>            # after the API changes
BOSBOOKS_URL=http://127.0.0.1:5173 BOSBOOKS_TOKEN=… tools/live-test.py target/release/bosbooks
```

`catalog.json` holds every endpoint, its fields and choices, read from the server's own code. `gen-catalog.sh <checkout> --check` fails when it is out of date. The live test writes records: use a throwaway install.

## License

[MIT](LICENSE)
