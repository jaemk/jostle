# jostle

Runs a flaky test again and again, as it is and under conditions that make timing bugs likely,
and reports which condition made it fail.

```
jostle cargo test flaky_one
```

Build the program first (`cargo test --no-run`, `make build`, and so on). The first run
would include the build, and the search would measure that instead of the test.

A test that fails one run in fifty usually depends on timing, load, the network, the clock,
or the time zone. jostle compares how often it fails under each condition. The answer is a
condition you can run at will.

Linux only. Install with `cargo install --path .`. The command is `jostle`:

```
jostle cargo test flaky_one        # search, up to 5 minutes
jostle --for 20m make check        # search longer
jostle --with threads=2ms --times 50 ./test.sh
jostle --list                      # the conditions, and which of them work here
```

The options come first. A command that starts with a dash needs `--` before it, and every
word after the command belongs to the command.

## An example

`examples/race.py` assumes that a worker thread is ready within 20 ms. It passes on a quiet
machine.

```
$ jostle python3 race.py
It fails when its threads and processes are timed differently.

  as it is                 0 of 31 runs failed
  threads up to 5 ms late  9 of 28 runs failed  (about 1 in 200 by luck)

Stronger values:
  threads up to 10 ms late  8 of 16 runs failed
  threads up to 20 ms late  14 of 16 runs failed  <- fails most often

Each kind of call alone, at 20 ms:
  threads (start) up to 20 ms late  3 of 8 runs failed
  threads (wait) up to 20 ms late   0 of 5 runs failed
  threads (wake) up to 20 ms late   4 of 4 runs failed  <- enough by itself
  threads (yield) up to 20 ms late  0 of 5 runs failed

What it says when it fails (41 of 41 failures, it exited with status 1):
  worker not ready after 28 ms
One of them in full: ~/.local/state/jostle/20261231-032600-13273/threads-5ms-1.log

To run it under this condition again:
  jostle --with threads:wake=20ms python3 race.py

All outputs: ~/.local/state/jostle/20261231-032600-13273

Left out, because they do not work here:
  clock: libfaketime is not installed. To fix: install it (apt install
    faketime, or dnf install libfaketime), or name the library in
    JOSTLE_LIBFAKETIME.
```

The paths show `~/.local/state` where the run had a temporary state directory.

While it searches, jostle shows a block on the terminal with a row for each condition and a
mark for each run (`.` passed, `F` failed, `s` too slow). The answer goes to standard output
and the progress to standard error. `--json` prints the answer as JSON.

When the failure is rare, the answer lists stronger values of the condition and the one that
failed most often. When it is common, it lists milder values from the mildest, and marks the
mildest that still fails.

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
how to fix it. `clock` needs libfaketime: install it, or set `JOSTLE_LIBFAKETIME` to the
path of `libfaketime.so.1`.

## How it decides

1. It runs the command 3 times as it is. If all three fail, it is broken and not flaky, and
   jostle says so.
2. Each round runs it once under every condition, in random order, and once as it is. All
   the plain runs are pooled.
3. It looks for a finding after rounds 3, 4, 5, 7, 10, 14, 20, and so on (about 1.4 times
   further apart each time) and at the end, not after every round. A condition is found
   when it has at least 3 failures and Fisher's exact test (one-sided) against the plain
   runs gives p below 0.01 divided by the number of conditions tried. The answer prints p
   times the number of conditions (at most 1) as "about 1 in N by luck".
   A condition that fails every time is found after 4 or 5 rounds. When that takes longer than
   the search has, jostle says so after the first runs, with the time to give to `--for`.
4. It then looks closer, within as much time again as the search took (at least 30 s). When
   the condition failed in fewer than half the runs, it tries stronger values (up to
   8 or 16 programs, a doubled TIME three times) until one fails in 8 of 10; otherwise it
   tries milder values. Each value gets as many runs as give 5 failures at the rate seen
   (8 at least, 30 at most). For `disk`, `net`, and `threads` it also tries each kind of
   call alone at the value that failed most often.
5. If it fails and no condition makes it fail more often, it says it is flaky with no cause
   found. When it failed less often under the conditions that slow it down (all of them
   together, p below 0.02), it says so: something may go on before another part is ready.

A run that takes much longer than the plain runs (the limit is 10 times the slowest plain run,
leaving out a first run that took over 3 times the next, and the condition's expected
slowdown, at least 30 s) is stopped and counts as neither passed nor failed. `--limit TIME`
sets it.

`--match TEXT` counts only the failures whose output has TEXT. Failures that print something
else are shown as "other". Output is grouped after numbers, addresses, and temporary paths are
taken out, so that failures that differ only there are one group.

jostle exits 0 when the command never failed, 1 when it failed, 2 on a usage error or when
the command cannot start, and 130 when interrupted.

## Where the outputs go

Each search keeps the output of its runs in `~/.local/state/jostle/DATE-TIME-PID/` (the
date and time are UTC), under the name of the condition and the number of the run.
`~/.local/state/jostle/last` is a link to the newest one. A search keeps the newest 5 and
removes older ones unless the search that made them still runs, so two searches at the same
time do not touch each other's files. `XDG_STATE_HOME` moves the directory.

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
the test says so. To run the `clock` test, put libfaketime where `local/faketime/` expects
it (`apt-get download libfaketime`, then `dpkg-deb -x FILE.deb local/faketime/root`) or set
`JOSTLE_LIBFAKETIME`.
