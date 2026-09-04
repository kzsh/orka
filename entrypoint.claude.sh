#!/bin/bash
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
