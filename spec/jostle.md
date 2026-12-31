# jostle

A command line tool that finds out why a test is flaky. It runs a command many times as it is and
under different conditions, such as little CPU, a slow disk, a slow network, or several copies at once,
compares how often it fails, and says which condition makes it fail and how to reproduce that.

```
jostle cargo test new_moon                 # find what makes it fail
jostle --with cpu=20 cargo test new_moon   # run it under one condition
jostle --list                              # the conditions, and which of them work here
```

Linux only, without root, on any kernel since 5.6. It works on any command, whatever it is written in.

## Conditions

### JOSTLE-1
A condition is written as `name` or `name=value`. A value that is left out is the default.

| Condition | What it does | Default | How |
|-----------|--------------|---------|-----|
| `plain` | nothing | | |
| `cpu=PERCENT` | gives it this much of one CPU | 20 | a cgroup with a quota, by `systemd-run --user --scope` |
| `cores=N` | lets it use only N CPUs | 1 | the CPU affinity |
| `busy=N` | puts it on one CPU with N programs that never rest | 4 | the CPU affinity, and N processes of jostle's own, each in its own session |
| `disk=TIME` | makes each open, sync, rename, and removal of a file take this much longer | 20ms | seccomp user notifications |
| `net=TIME` | makes each connect, accept, send, and receive on a socket take this much longer | 20ms | the same |
| `threads=TIME` | holds back the start of threads and processes, and the waiting and waking of threads, by random times up to this | 5ms | the same |
| `offline` | connections to other machines fail with "network is unreachable", those to this one work | | the same |
| `together=N` | runs N copies at the same time | 4 | |
| `zone=NAME` | another time zone, by `TZ` | Pacific/Kiritimati | |
| `clock=DATE` | starts at another date and time, by `libfaketime` where it is installed | the last second of the month | |

### JOSTLE-2
The seccomp filter is installed in the child before the command starts, with `no_new_privs`, and all of
its descendants inherit it. The listener goes to jostle, which waits as long as the condition says and
lets the call go on. Calls that wait at the same time do not wait for each other. A read, write, or
close is held back only when `net` applies and it is on a socket. Calls of another architecture than
jostle's own go on as they are. `no_new_privs` means that `sudo` and other setuid programs do not work
under these conditions, and jostle says so when the command seems to use one.

### JOSTLE-3
A condition that does not work here (no user systemd, no `libfaketime`, seccomp not allowed) is left
out, and the answer says why and what would make it work. `--list` shows all conditions with what they do
in a few words and their default, one line each, and marks only those that do not work here. `--with` on
one that does not work is an error.

### JOSTLE-4
Each run is in its own process group and gets no input. When it is over, everything it started is
stopped, also what has left the group: jostle is the subreaper of all of them. The same happens on
Ctrl-C, which then shows what was found so far.

## Runs

### JOSTLE-5
The options come first and the command after them. `--` between them is only needed when the command
starts with a dash: `jostle cargo test new_moon` works. A run fails when the command does not exit with
0 or is ended by a signal. With `--match TEXT` only those count whose output has the text, and other
failures are counted and shown apart. A run that takes more than ten times as long as the slowest plain
one, times what the condition itself is expected to slow it down, and at least 30 seconds, is stopped
and counted as `too slow`, which is no failure by itself. The first plain run is left out of that when it
took over three times as long as the next, as it may have built the program. `--limit TIME` sets the
limit by hand.

### JOSTLE-6
Failures are grouped by what they say: the last lines of the output, with numbers, times, hex numbers,
paths of temporary files, and colors taken out. The most frequent group is shown in full, up to 20
lines, the others with their first line and count. All outputs of a search are kept in a folder of its
own, `$XDG_STATE_HOME/jostle/DATE-TIME-PID/` (`~/.local/state` when it is not set), named after the
condition and the number of the run, and the summary names the file of a failure. `last` is a link to the
newest of these folders. The newest five are kept, and older ones are removed unless their search is
still running.

## The search

### JOSTLE-7
It starts with three plain runs. If all of them fail it stops: the command is broken, not flaky. Then
it goes in rounds, each with one run of every condition in a random order and one plain run, so that a
change of the machine during the search affects all of them alike. Conditions that are a multiple of a
plain run long get their share: a round never gives one condition more than a third of the time that is
left when others have had fewer runs.

### JOSTLE-8
A condition is found when it has failed at least 3 times and Fisher's exact test, one-sided against all
plain runs, gives less than 0.01, divided by the number of conditions that are tried. Looking after each
round would find something by luck sooner or later, so jostle looks after rounds 3, 4, 5, 7, 10, 14, 20,
and so on, each about 1.4 times the one before, and at the end. Then the search stops, unless `--all` is
given. Without a finding it goes on until the time is over: `--for TIME`, 5 minutes when it is not given.
`--times N` gives the number of runs of each condition instead. The chance that the answer names (`about
1 in 110 by luck`) is the result of the test times the number of conditions.

A condition that fails every time is found after 4 or 5 rounds at the earliest. When the plain runs show
that this takes longer than the search has, jostle says so at once, with the time that it needs and what
to do: `A run takes 2m 10s. Finding a cause takes at least 2h 05m.` and `Give it more time (--for 5h) or
fewer conditions (--try).` The answer repeats it.

### JOSTLE-9
A found condition that has a strength is then looked at more closely, within as much time again as the
search took, and at least 30 seconds:

1. If it failed in less than half of its runs, jostle tries stronger values (`cpu` 10, 5; `busy` 8, 16; a
   `TIME` doubled, three times) until one fails in at least 8 of 10, and goes on with the one that failed most
   often.
2. If it failed in half of its runs or more, jostle looks for the mildest value at which it still fails at
   least half as often (`cpu` 80, 60, 40, 30; `busy` 1, 2, 3; a `TIME` halved each time).
3. For `disk`, `net`, and `threads` it tries each kind of call alone (`net:connect=20ms`), at the value that
   failed most often, and names those that are enough.

Each value gets enough runs that the rate it is compared with would give 5 failures, at least 8 and at
most 30, and stops when it is clear. It counts as failing with half of the expected failures, and with 2
at the least. A value that got fewer than 8 runs before the time was over is shown, but is never the one
that failed most often. All of these values can be given to `--with`.

### JOSTLE-10
The answer is one of these, in words, with the counts behind it:

- a condition makes it fail: `It fails when it gets little CPU.` Then the counts of plain, the condition,
  and the values that were tried, what the failure says, and the command that reproduces it: with the
  one kind of call that is enough, if there is one, and else the value that failed most often
- it fails now and then whatever the condition: the rate, over how many runs, and that no condition made
  a difference
- it fails now and then, and less often when it is slowed down: the same, and the failures of all runs under
  `cpu`, `cores`, `busy`, `disk`, `net`, `threads`, and `together` against those of the others, when Fisher's
  test gives p below 0.02. A test that reads something before it is there fails like that, and no condition
  can make it fail more often
- it never failed: how many runs of what, and what to try next (`--for`, more specific command, or that
  conditions were left out)
- it always fails, or can't be started

### JOSTLE-11
The exit code is 0 when no run failed, 1 when any did, 2 for a wrong option or a command that can't be
started, and 130 after Ctrl-C.

## Output

### JOSTLE-12
On a terminal the search is one block that is drawn again in place: a line for each condition, in words
(`20% of one CPU`), with a mark for each run (a dot for passed, `F` for failed, `s` for too slow, and one
that shows the run that is under way), and `5 of 8 failed`. Under it are how long it has run and what is
left. Marks that do not fit are summed up at the front. It works from 60 columns, follows a change of
width, and leaves the terminal as it was, also after Ctrl-C and a panic. At the end the block stays, with
the time it took under it, and the answer follows after an empty line.

### JOSTLE-13
Elsewhere (a file, a pipe, CI) it prints one line when a round is over, and the same answer. Color is
used only on a terminal and not with `NO_COLOR` or `--color never`, and never as the only sign. `--json`
prints the answer as one JSON object, with every run, to standard output, and nothing else there.

### JOSTLE-14
`--with` runs the command under the given condition (or several, `--with cpu=20 --with net=50ms`, all at
the same time) 10 times or as often as `--times` says, shows the same block with one line, and ends
with the counts and failures. `--until-fail` stops at the first failure and prints its output in full.

## Tests

### JOSTLE-15
The tests have small flaky programs, each with one known cause: a time limit that is too short for a
slow machine, a race between two threads, one between a check of a file and its use, a server that is
asked before it listens, a fixed port, a fixed path for a temporary file, a date in the local time zone,
and a request to another machine (to an address of TEST-NET-1, so that nothing is sent to anyone). For
each of them jostle finds the condition that brings it out, and none for a program that fails at random
or never. Statistics, the filter, the parsing of conditions, the grouping of failures, and the drawing
of the block have unit tests. The clean-up after a run, Ctrl-C, and the terminal are tested on the
built program, the latter in a pseudo terminal.
