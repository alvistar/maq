# Tutorial: your first queue

You will run two jobs that do not fit together in a small memory budget, watch the second one wait
for the first, and read the queue with `maq status`. At the end you will know what maq prints, when,
and how to set the budget back.

## What you need

- A Mac on Apple Silicon with maq installed and its service running:

  ```sh
  brew install alvistar/tap/maq
  maq service install
  ```

- Two terminal windows.

## Step 1: check that the daemon answers

```sh
maq status
```

```
ID	STATE	REQUEST	RESERVATION	FOOTPRINT	WAIT (MS)	ATTEMPT	CWD	COMMAND
```

Only the header: the queue is empty. If you see
`maq: daemon did not respond, run maq service install` after 30 seconds, the service is not running.
Run `maq service install` and try again.

## Step 2: make the budget small

The memory budget is the memory that all queue jobs together may reserve. By default it is 75 % of
your RAM, so two small test jobs would both start at once. Set it to 8 GiB for this tutorial:

```sh
mkdir -p ~/Library/Application\ Support/maq
printf 'budget = "8G"\n' >> ~/Library/Application\ Support/maq/config.toml
maq service install
```

If your `config.toml` already has a `budget` line, edit that line instead: a key written twice is
invalid TOML, and the daemon refuses to start. The daemon reads `config.toml` only when it starts;
`maq service install` restarts it.

## Step 3: start a job that takes most of the budget

In the first terminal:

```sh
maq run --mem 6G -- sleep 30
```

```
maq: granted
```

`--mem 6G` is the job's memory request. It fits in 8 GiB, so maq grants it at once and runs `sleep`.
From now on maq stays silent until the job ends.

## Step 4: start a job that does not fit

In the second terminal, within 30 seconds:

```sh
maq run --mem 4G -- sh -c 'echo hello from job B; exit 3'
```

```
maq: waiting for memory: need 4G, 2G free in budget
```

6 GiB are reserved, so 2 GiB are free and the 4 GiB job waits. Look at the queue from either
terminal:

```sh
maq status
```

```
ID	STATE	REQUEST	RESERVATION	FOOTPRINT	WAIT (MS)	ATTEMPT	CWD	COMMAND
2	running	6G	6G	999640B	0	1	"/Users/you/src"	["sleep", "30"]
3	waiting	4G	0G	-	3008	1	"/Users/you/src"	["sh", "-c", "echo hello from job B; exit 3"]
```

The running job reserves its 6 GiB request, even though `sleep` uses about 1 MB (`FOOTPRINT`). A
reservation is the request or the measured footprint, whichever is larger.

## Step 5: watch the second job start

When `sleep` ends, the second terminal continues:

```
maq: granted
hello from job B
```

```sh
echo $?
```

```
3
```

`maq run` returns the command's own exit code, so scripts and agents can use it in place of the
command.

## Step 6: set the budget back

Remove the `budget` line you added, then restart the daemon:

```sh
sed -i '' '/^budget = "8G"$/d' ~/Library/Application\ Support/maq/config.toml
maq service install
```

## What you built

You ran a queue with a memory budget: a job starts only when its memory request fits, and it waits
with a reason on stderr when it does not. The same queue is shared by every terminal, repo and agent
on the Mac.

Next:

- [How to send agents and builds through maq](how-to/send-work-through-maq.md): choose `--mem`,
  and what happens inside CI and nested calls.
- [How to choose a profile](how-to/choose-a-profile.md): how close to memory trouble maq lets the
  Mac go.
- [How maq protects memory](explanation/how-maq-protects-memory.md): the parts this tutorial did
  not show, which act under memory pressure.
