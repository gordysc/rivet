#!/bin/sh
# Stands in for the Antigravity command-line tool in the tests of `providers.rs`. It calls nobody.
#
# The first folder of PATH is the test's own. This script writes what it was asked to a `log` there.
dir=${PATH%%:*}
known=9f53a9f6-14bf-45c4-81a6-f6a7194a4927

if [ "$1" = conversations ]; then
  echo "$*" >>"$dir/log"
  case $4 in
    "$known") exit 0 ;;
    # Stands for a failure that can pass, such as a locked file.
    ffffffff-*) exit 2 ;;
    *)
      echo "Error: conversation \"$4\" not found" >&2
      exit 1
      ;;
  esac
fi

printf '{"event":"init","conversation_id":"%s"}\n' "$known"
IFS= read -r prompt
# The note must exist by the time the prompt arrives.
[ -e "$dir/leftovers/$known" ] && echo "noted first" >>"$dir/log"
case $prompt in
  *hang*) exec sleep 60 ;;
esac
printf '{"event":"result","result":{"status":"SUCCESS","response":"Better."}}\n'
