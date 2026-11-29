# checkd-agent

`checkd-agent` runs one host's checks on that host. It is the remote
worker of [workers.md](workers.md) built on its own, for Linux and Windows:
it connects out to the engine over TLS, says who it is with a token, and
runs the jobs it gets. Nothing listens on the monitored host, and the
engine needs no SSH access to it.

Through an HTTPS proxy or tunnel, the agent reaches the engine as a
WebSocket (`--engine wss://checkd.example.com/workers`, with the engine's
`websocket=` listener behind it); see [workers.md](workers.md).

NRPE keeps working beside it: a service with `check_nrpe` runs on the
engine as before. An agent is an alternative for hosts where an outgoing
TLS connection is easier than an incoming NRPE port.

## Where its jobs come from

An agent is named after its host. The engine sends a host's **service**
checks to the worker whose pool is `host_<host name>`. The host's own check
stays where it was, usually on the engine, so a host whose agent has
stopped still shows up or down. While no agent of a host is connected, its
services get `orphan_return` (UNKNOWN by default), with an output that
names the pool.

A service that checks the host from outside (a port, a web page, a
certificate) keeps to the engine with the custom variable

    _CHECKD_RUN_ON  engine

and one that only makes sense on the host (`checkd:disk`,
`checkd:memory`) keeps to the agent with `_CHECKD_RUN_ON agent`: without
an agent it gets `orphan_return`, and the engine never makes it of its
own machine instead.

The rule comes after `queue_custom_variable` and before the group rules of
[workers.md](workers.md#where-a-job-runs).

## The engine's side

In the workers' file:

    agents=agents

Each `<host>.token` file in that directory (relative to the workers' file)
is an agent: the worker `<host>` with the pool `host_<host>`. Host names
are letters, digits, `.`, `-` and `_`. checkd reads an agent's token when
the agent connects, and every few seconds while it stays: deleting or
replacing the file lets that agent go at once, and leaves the others
alone. Which hosts have an agent, for routing their checks, is read at
start and at each reload (`SIGHUP` or `RESTART_PROGRAM`). A token file
checkd cannot read is left out with a warning; it does not stop the
engine. checkd needs to read the files: run it as the user that writes
them, or give it their group.

    head -c 24 /dev/urandom | base64 | tr -d '=+/\n' > agents/web1.token
    kill -HUP $(pidof checkd)

A `<host>.new` file is a token not in use yet: checkd lets its agent in,
in the pool `waiting_<host>`, which no check goes to, so the host's checks
stay where they were. nuthatch's Agents page writes one, prints the command
that installs the agent, and once the agent has connected renames it to
`<host>.token` and reloads checkd.

## Inventory

Once connected, an agent of an `agents=` directory sends what its
machine is and runs: its own version (`agent`, as `--version` says it),
the system and its version, processors, memory,
disks, the services running, the TCP ports listened on, and the kind
of container it runs in (`lxc`, `docker`, as systemd writes it in
`/run/systemd/container`; empty on a machine of its own). It sends it
again once a day. checkd writes it to `<host>.inventory.json` beside the
token, where nuthatch reads it to propose checks. Gathering it only
reads: on Linux from `/proc`, `/run`, `statvfs` and `systemctl list-units`; on
Windows by one fixed PowerShell script (`local.rs`). An agent of a
`worker=` line is not asked.

The inventory is the agent's word: whoever holds the host's token can
say what they like in it. nuthatch treats it as such, as text it
proposes from and never runs.

## Updates

With `--update-from <url>` the agent asks there every five minutes,
with its token, whether it is to be replaced (`<url>?arch=…&have=<its
SHA-256>`, answered `none` or `update <file> <SHA-256>`). If so it
fetches `<file>` from `/agent/bin/` beside the URL, checks the SHA-256,
runs it once (`--version`), puts it in place of its own binary and
ends; its service manager starts the new one. nuthatch answers there
(its docs/agents.md). `--update-pin` is the SHA-256 of the server's
public key, in hex, when its certificate is not from a public
authority; plain `http://` is taken only to this machine.

The agent runs as its own user, so its binary must be in a directory
that user may write, as nuthatch's installer puts it. `checkd worker`
refuses `--update-from`: it is updated with checkd. Linux and Windows
(x86_64); a Windows agent asks with `&os=windows`.

### Signed binaries

With `--update-signer <file>`, PEM certificates, the agent takes only
a binary signed by one of their keys: Ed25519, ECDSA P-256 or P-384, or
RSA (PKCS#1 v1.5, SHA-256). Only the keys count; the certificates'
issuers and dates do not, so a certificate renewed with the same key
goes on working. The agent asks with `&signer=<SHA-256 of each key>`,
in hex, separated by commas, and `&keys=1` (it takes handovers, below);
the answer is `update <file> <SHA-256> <time> <signature>`: the
signature, in hex, is of

    checkd-agent update
    <file>
    <SHA-256>
    <time>

each line ending in a newline, `<time>` in seconds since 1970. The
agent keeps the time of the binary it has (`checkd-agent.signed`
beside it) and refuses one signed at that time or before: an old binary
with a good signature does not come back. A binary that is not signed,
or not by one of those keys, is refused.

### Keys kept away from nuthatch

`checkd sign` makes and uses keys kept by whoever builds the agents (in
a password manager), never by nuthatch, which is given their
certificates only (nuthatch's docs/agents.md says how to set it up):

- `checkd sign --new-keys <dir>`: two Ed25519 keys, a signing key and a
  recovery key, each said once as a line of text (`checkd-key-1:` and
  its 32-byte seed in hex) and asked back before their certificates are
  written to `<dir>/signing.crt` and `<dir>/recovery.crt`.
- `checkd sign <dir>`: asks for a key, without showing it, and signs
  the binaries listed in `<dir>/SHA256SUMS`, each read again first, into
  `<dir>/SIGNATURES`: a line for each, `<file> <SHA-256> <time>
  <signature>`, the signature as above.
- `checkd sign --replace-key <cert> <dir>`: asks for the recovery key
  and writes `<dir>/KEYS`, a handover to the key of `<cert>` (the file's
  one certificate alone) as the signing key, and to the recovery key,
  which signs it. A lost recovery key is not replaced so: the agents are
  installed again, with new keys.

A key is never written to a file; new keys are shown on the terminal,
not on a stdout sent elsewhere.

### Handovers of keys

The keys an agent takes, a signing key and a recovery key in that order,
change only by a handover:

    checkd-agent keys
    <time>
    <the new keys' certificates, PEM>
    signature <hex>

The signature is of everything before its line. It gives two
certificates: a new signing key, then the recovery key, which signs it
and stays (an agent of one key, from before, takes two keys from a
handover that key signed). Its time is later than the last the agent
took, and not more than a day from now.

nuthatch passes a handover to an agent that asks with exactly the keys
it leads from, first in the answer: `keys <the handover, hex>` on a line
of its own, then the answer as above. The agent keeps one it takes
(`checkd-agent.keys`, one per line, in hex) and at each start takes them
again, from the certificates of `--update-signer`, passing over one that
does not follow; one it does not take is said and passed over, and the
rest of the answer read. nuthatch installs an agent with a line
`checkd-agent keys at <time>` in the `--update-signer` file, the time of
the last handover, so that it takes none from before.

### Going back

A new binary is on trial (`checkd-agent.trial`) until it connects to an
engine. One that has not within ten minutes, or was started three times
without, puts the binary before it (`checkd-agent.old`) back and ends,
to be started anew; the one it replaced is refused for a day
(`checkd-agent.refused`, and `&refused=<SHA-256>` when it asks), so that
it is not fetched again at once.

## Building

    cargo build --release -p checkd-agent

or, for Linux (x86_64 and aarch64, static) and Windows (x86_64) at once,
in a container so that nothing is installed here:

    scripts/build-agents.sh

The binaries and their `SHA256SUMS` land in `dist/agent/`. Each release
on GitHub has the same, as `checkd-agents-<version>.tar.gz`.

## On the host

The options are those of `checkd worker`:

    checkd-agent --engine engine.example.test:4730 --name web1 \
        --token-file /etc/checkd-agent/token --ca /etc/checkd-agent/ca.crt \
        --restrict-path /usr/lib/nagios/plugins

What the engine sends an agent is its host's service command lines,
with their arguments and `$USERn$` values filled in: a password or SNMP
community in a check goes to that host. Keep such checks on hosts
without an agent, or with NRPE.

`--restrict-path` is worth giving: without it the agent runs any command
line the engine sends, as its own user.

On Linux it runs as a systemd service under a user of its own. On Windows
it runs as a scheduled task at startup, as `LOCAL SERVICE`.

## On Windows

Not yet tried on a Windows machine: `runs/agent-windows/run` runs the
Windows build under Wine against a real engine.

- Command lines are read as on Linux, so `\` escapes the next character.
  Write paths with `/` (`"C:/Program Files/checkd/check_disk.exe"`) or in
  single quotes (`'C:\Program Files\checkd\check_disk.exe'`).
  `--restrict-path` takes either slash and ignores case.
- A command line that needs a shell runs under `cmd.exe /d /s /c`.
- At its timeout a command is stopped with everything it started
  (`taskkill /t`).
- `checkd:ping` and `checkd:load` are not available; `checkd:tcp`,
  `checkd:http`, `checkd:cert`, `checkd:disk`, `checkd:memory`,
  `checkd:cpu` and `checkd:service` are.
- `--load-limit*` has no effect: Windows has no load average.
