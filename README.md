# stratum-observer

A work-in-progress tool to visualize and record stratum mining jobs.

## Running it

Copy `config-example.toml` to `config.toml` and edit it, or point the
environment variable `CONFIG_FILE` at a configuration file somewhere else.

The program is meant to keep running. A pool that cannot be reached, or whose
connection breaks, is tried again while the other pools carry on. The program
never finishes its work on its own, so when it stops by itself something is
wrong, and the exit code is never 0. Run it under a service manager that
restarts it, for example a systemd unit with `Restart=always`.

| exit code | what happened |
| --- | --- |
| 1 | the websocket server could not listen on `websocket_address`, or stopped taking jobs |
| 2 | the database writer stopped taking jobs; as it keeps trying to reach the database, this only happens when it crashed |
| 3 | neither `postgresql_url` nor `websocket_address` is set, so there is nothing to do |
| 4 | no pool is left to send jobs: the task of every pool crashed |
| 101 | the configuration could not be loaded, for example because the file is missing or not valid |

A crash is a Rust panic, and the log says where it happened. A crashed
websocket server or database writer is only noticed when the next job comes
in. A crash elsewhere does not stop the program: when the task of one pool
crashes, that pool is left out until the program is restarted.

## Development

Build and test the project with cargo:

```
cargo build
cargo test
```

The build needs a C linker and the PostgreSQL client library (libpq). If you
use Nix, `nix-shell` gives you a shell with everything needed, for example
`nix-shell --run 'cargo test'`.

Tests that talk to a database only run when the environment variable
`TEST_DATABASE_URL` points to a PostgreSQL database. The script
`scripts/with-test-db.sh` starts a temporary database, sets the variable and
removes the database again afterwards:

```
scripts/with-test-db.sh cargo test
```

### Mutation testing

[cargo-mutants](https://mutants.rs) changes the code in small ways and checks
that the tests notice, which shows where the tests are not looking:

```
cargo mutants
scripts/with-test-db.sh cargo mutants   # also runs the database tests
```

The results land in `mutants.out/`, `missed.txt` being the interesting one:
every change listed there went unnoticed by the tests. The settings, for
example the files that are left out, are in `.cargo/mutants.toml`.
