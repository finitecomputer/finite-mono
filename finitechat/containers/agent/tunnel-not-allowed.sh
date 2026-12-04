#!/bin/sh
# FIN-979: the Runtime image's cloudflared and ngrok. A tunnel puts this
# computer on the internet, so these explain the rule instead. A nudge, not a
# wall: the Runner hosts block Cloudflare's tunnel port, but an agent can still
# download another binary. The first two lines are shared with fragment.
cat >&2 <<EOF
${0##*/} is not available on this computer: tunnels and port forwarding are not allowed here.
A tunnel puts this computer on the internet, and exposes your owner's accounts and credit to anyone who finds it.
To share a static site, publish it with Finite Sites (load the website-building-finite skill). An app that needs a server can't be hosted on Finite: tell your owner, and suggest hosting it elsewhere.
EOF
exit 1
