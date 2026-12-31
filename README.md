# jostle

Runs a flaky test under conditions that make timing bugs likely, and reports which condition
made it fail.

A test that fails one run in fifty usually depends on timing, load, the network, the clock,
or the time zone. jostle runs the command again and again, as it is and under each condition,
and compares how often it fails. The answer is a condition you can run at will.

```
cargo install --path .
```

Linux only. The command is `jostle`:

```
jostle -- cargo test flaky_one     # search, up to 5 minutes
jostle --for 20m -- make check     # search longer
jostle --with threads=2ms --times 50 -- ./test.sh
jostle --list                      # the conditions, and which of them work here
```

## An example

`examples/race.py` assumes that a worker thread is ready within 20 ms. It passes on a quiet
machine.

```
$ jostle -- python3 race.py
It fails when its threads and processes are timed differently.

  as it is                 0 of 11 runs failed
  threads up to 5 ms late  6 of 8 runs failed  (about 1 in 970 by luck)

Milder values, from the mildest:
  threads up to 312 us late  0 of 6 runs failed
  threads up to 625 us late  3 of 7 runs failed  <- the mildest that still fails

Each kind of call alone:
  threads (start) up to 625 us late  0 of 6 runs failed
  threads (wait) up to 625 us late   0 of 6 runs failed
  threads (wake) up to 625 us late   0 of 6 runs failed
  threads (yield) up to 625 us late  0 of 6 runs failed
  None of them is enough by itself; it takes more than one.

What it says when it fails (9 of 9 failures, it exited with status 1):
  worker not ready after 33 ms
The whole output of one of them: ~/.local/state/jostle/last/threads-5ms-2.log

To run it under this condition again:
  jostle --with threads=625us -- python3 race.py
```

While it searches, jostle shows a block on the terminal with a row for each condition and a
mark for each run (`.` passed, `F` failed, `s` too slow). The answer goes to standard output
and the progress to standard error. `--json` prints the answer as JSON.

## Conditions

| Condition | What it does | Needs |
|-----------|--------------|-------|
| `cpu=PERCENT` | gives the command a part of one CPU (default 20) | `systemd-run --user` |
| `cores=N` | lets it use only N CPUs (default 1) | |
| `busy=N` | N programs that never rest share the command's CPU (default 4) | |
| `disk=TIME` | holds back opening, creating, syncing, renaming, and removing files (default 20ms) | seccomp |
| `net=TIME` | holds back connecting, accepting, sending, receiving, and closing sockets (default 20ms) | seccomp |
| `threads=TIME` | holds back starting threads and processes, futex waits and wakes, and `sched_yield`, each by a random time up to TIME (default 5ms) | seccomp |
| `offline` | connecting to or sending to anything but this machine fails with "Network is unreachable" | seccomp |
| `together=N` | runs N copies at the same time (default 4) | |
| `zone=NAME` | sets `TZ` (default Pacific/Kiritimati, 14 hours from UTC) | |
| `clock=DATE` | starts the clock at another date and time (default the last second of the month) | libfaketime |

`disk`, `net`, and `threads` take a kind of call to hold back only that one, e.g.
`net:connect=20ms` or `threads:wake=5ms`. `--list` shows the kinds.

`disk`, `net`, and `threads` use a seccomp filter with user notification. Only the calls
above go to jostle, so a program is slowed by a small factor. Reading a file is held back
only outside system directories (`/usr`, `/lib`, `/etc`, `/proc`, `/sys`, `/dev`, and
similar), so the program itself starts at full speed. Reads and writes count only on sockets.

A condition that does not work on this machine is left out, and the answer says which and
how to fix it.

## How it decides

1. It runs the command 3 times as it is. If all three fail, it is broken and not flaky, and
   jostle says so.
2. Each round runs it once under every condition, in random order, and once as it is. All
   the plain runs are pooled.
3. A condition is found when it has at least 3 failures and Fisher's exact test (one-sided)
   against the plain runs gives p below 0.01 divided by the number of conditions tried.
   The answer prints it as "about 1 in N by luck".
4. It then runs milder values (8 runs each) to find the mildest that still fails, and each
   kind of call alone for `disk`, `net`, and `threads`.
5. If it fails and no condition changes how often, it says it is flaky with no cause found.

A run that takes much longer than the plain runs (the limit is 10 times the slowest plain run
and the condition's expected slowdown, at least 30 s) is stopped and counts as neither passed
nor failed. `--limit TIME` sets it.

`--match TEXT` counts only the failures whose output has TEXT. Failures that print something
else are shown as "other". Output is grouped after numbers, addresses, and temporary paths are
taken out, so that failures that differ only there are one group.

jostle exits 0 when the command never failed, 1 when it failed, 2 on a usage error or when
the command cannot start, and 130 when interrupted.

## What it cannot do

- A program that uses `io_uring` goes around the seccomp filter: its file and network calls
  are not held back and `offline` does not apply.
- The filter sets `no_new_privs`, so a command that runs `sudo` or another setuid program
  cannot gain privileges under `disk`, `net`, `threads`, or `offline`. jostle warns when the
  command seems to do that.
- `clock` changes what the command reads through libc. A program that reads the clock with
  its own system calls (Go, for example) does not see it.
- It does not know your test's cause. It finds a condition that makes the failure likely, and
  the output of the failing runs.
- Output is read from standard output and standard error together; the last 4 MiB of each run
  is kept.

When it stops, every process the command started is killed, including those that left the
process group.

## Building

```
make build     # target/release/jostle
make test
make lint
make install
```

It needs Rust 1.95 and Linux. `python3`, and `script` from util-linux for the terminal test,
are used by the tests. A condition that does not work where the tests run is left out, and
the test says so.
