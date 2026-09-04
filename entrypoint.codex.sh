#!/bin/bash
echo "====================="
echo "Orka: codex"
echo "====================="
which codex
codex --version
# ORKA_PROXY lists the key names orka concealed behind its credential proxy;
# a listed key holds a per-run token, not the real credential.  A key reported
# `set` is the raw credential, readable by the agent, hence the warning color.
key_status() { # $1 = key name, $2 = its value
  case " $ORKA_PROXY " in *" $1 "*) echo proxied; return ;; esac
  if [ -n "$2" ]; then printf '\033[33mset\033[0m'; else echo unset; fi
}
echo "OPENAI_API_KEY=$(key_status OPENAI_API_KEY "$OPENAI_API_KEY")"
if [[ -n $DEBUG ]]; then
  echo 'press any key to continue'
  read test
fi

codex "$@"
