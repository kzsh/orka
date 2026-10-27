#!/bin/bash
# Under --network proxy the container has no network but loopback.  Relay
# the sandbox's 127.0.0.1:$ORKA_EGRESS_PORT, which HTTP(S)_PROXY points at, to
# orka's egress proxy through the mounted socket, and wait until it listens.
if [[ -n $ORKA_EGRESS_SOCKET ]]; then
  if ! command -v socat >/dev/null; then
    echo "orka: socat is required for the egress proxy but is not in the image;" >&2
    echo "      add it to your Dockerfile.base or pass --network host" >&2
    exit 1
  fi
  socat TCP-LISTEN:"$ORKA_EGRESS_PORT",bind=127.0.0.1,fork,reuseaddr \
    UNIX-CONNECT:"$ORKA_EGRESS_SOCKET" &
  for _ in $(seq 50); do
    (exec 3<>"/dev/tcp/127.0.0.1/$ORKA_EGRESS_PORT") 2>/dev/null && break
    sleep 0.1
  done
fi
# Always prepend the isolated claude install dir first so it wins over any
# PATH injected by a --env flag from a preset.
export PATH="/opt/claude-bun/bin:$PATH"

echo "====================="
echo "Orka: claude"
echo "====================="
which claude
claude --version
# ORKA_PROXY lists the key names orka concealed behind its credential proxy;
# a listed key holds a per-run token, not the real credential.  A key reported
# `set` is the raw credential, readable by the agent, hence the warning color.
key_status() { # $1 = key name, $2 = its value
  case " $ORKA_PROXY " in *" $1 "*) echo proxied; return ;; esac
  if [ -n "$2" ]; then printf '\033[33mset\033[0m'; else echo unset; fi
}
echo "ANTHROPIC_API_KEY=$(key_status ANTHROPIC_API_KEY "$ANTHROPIC_API_KEY")"
if [[ -n $DEBUG ]]; then
  # Give the user a chance to examine the environment before a screen clear
  echo 'press any key to continue'
  read test
fi

claude "$@"
