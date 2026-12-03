# Guest tunnel block

An agent can put its computer on the internet with a tunnel. Whatever the
tunnel exposes runs beside everything the agent holds: its identity key, its
owner's tokens, its chat history and the shared provider keys. FIN-979 tracks
the problem; FIN-981 tracks the owners whose sites use one today.

The Runner hosts import `nixos/modules/guest-tunnel-block.nix` through
`kata-runner-host.nix`. When enabled, its early boot unit
`finite-guest-tunnel-block.service` runs `infra/scripts/block-guest-tunnels`
to drop guest traffic to port 7844, TCP and UDP. Cloudflare tunnels reach
Cloudflare's edge only on that port, named tunnels and quick
`trycloudflare.com` ones alike, and nothing of ours uses it.

- raw PREROUTING drops a guest's packets to 7844 before conntrack, so no new
  tunnel connects. These rules are appended, so the CVE-2026-98432 barrier
  stays the first rule.
- mangle FORWARD drops the edge's packets to a guest on a flow the guest
  opened to 7844. Without it, a tunnel that was up before the block could
  keep delivering requests to the guest for minutes, losing only its replies.
  With both, a running tunnel goes silent both ways and times out.
- They match `nerdctl0`, nerdctl's default bridge, where live guests sit, and
  `finite0`, the network `kata-host-runtime.nix` declares but the Runner
  doesn't select (FIN-990). Covering both keeps the block if guests move.
- Neither bridge gives guests IPv6, so there are no ip6tables rules.

## What it doesn't block

ngrok, localtunnel, localhost.run, serveo, pinggy, bore, zrok and Tailscale
Funnel run over 443 or 22, so a port rule can't single them out. Blocking
their hostnames isn't possible either: guests don't resolve names through a
resolver we control. nerdctl copies the host's upstream nameservers into each
guest, so guests ask public resolvers directly, and with open egress they can
reach any resolver or DNS-over-HTTPS service anyway.

The rest is a nudge, not a wall. The Runtime image ships no tunnel binaries,
and `cloudflared` and `ngrok` on PATH explain the rule and fail, so an agent
learns it when it reaches for one. The website and publish-web-apps skills
say tunnels and port forwarding aren't allowed. The rule is deliberately not
in the per-turn system prompt. The image runs as root with apt, so an agent
can still download a binary; only Cloudflare's port is enforced.

## Turn it on

Only at the FIN-981 cutoff, or sooner if that is decided, and only with
explicit production authorization. Before, on each Runner host as root, with
the current `finite-status` bundle:

```sh
scripts/finite-status --tcp-security
scripts/finite-status --guest-tunnels
iptables -t raw -S PREROUTING
```

`--guest-tunnels` reports `block-off` and counts the tracked flows to 7844.
It reports `unknown` (`earlier-rule-may-skip-block`, exit 2) when a rule
before the block could skip it, such as an `ACCEPT` or a jump to another
chain, and lists those rules. Read them before trusting the block.
Set `finite.guestTunnelBlock.enable = true;` in `kata-runner-host.nix`, then
build and deploy each host's closure through its normal runbook. After the
switch, on each host:

- `scripts/finite-status --guest-tunnels` is green (`blocked`), and
  `--tcp-security` is still green, which proves the barrier is still first.
- From a test agent's container, not a customer's,
  `curl -v --max-time 15 https://region1.v2.argotunnel.com:7844` times out
  instead of connecting, and `https://finite.computer` still answers.
- `flows_to_7844` falls to zero as conntrack expires the old entries.
  It counts tracked flows, not live tunnels: a blocked tunnel's entry can
  outlive it by minutes.

To block before a closure can deploy, copy `infra/scripts/block-guest-tunnels`
to the host and run it as root with `--apply`. Those rules last until reboot,
and the probe reports `block-incomplete` until the closure with the unit
lands. If `--apply` fails, run `--remove` so no partial block is left.

If the unit fails to start, systemd runs its `--remove` and the block is off:
the probe reports `block-off`. Read `journalctl -u finite-guest-tunnel-block`,
fix the cause, then `systemctl restart finite-guest-tunnel-block.service`.
The script fails, rather than guessing, when it can't list the firewall.

## Roll back

Rollback deletes the rules. No agent restarts, and no user data is touched.

```sh
systemctl stop finite-guest-tunnel-block.service
scripts/finite-status --guest-tunnels
```

Stopping the unit removes exactly its rules and leaves the CVE barrier. It
fails if it can't list the firewall or a rule remains. Set
the option back to `false` and deploy, so a reboot doesn't bring the block
back; switching to that closure also stops the unit. Rules applied by hand
come off with `infra/scripts/block-guest-tunnels --remove`. Run both status
modes before and after.
