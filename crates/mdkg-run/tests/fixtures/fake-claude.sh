#!/bin/sh
FAKE_DIR=$(pwd)
# `claude auth status --json`: logged in to claude.ai unless a
# fake-logged-out file says otherwise.
if [ "$1" = auth ]; then
  # The login check's environment, for the launcher's env tests.
  env > "$FAKE_DIR/claude-auth.environ"
  if [ -e fake-logged-out ]; then echo '{"loggedIn": false}'; else echo "{\"loggedIn\": true, \"authMethod\": \"$(cat fake-auth-method 2>/dev/null || echo claude.ai)\"}"; fi
  exit 0
fi
# A stand-in for `claude -p --output-format stream-json`: records its
# arguments and prompt, then prints an init event and a result.
# It records into its working folder, and reads fake-mode there:
# ok | error | crash.
printf '%s\n' "$@" > "$FAKE_DIR/claude.args"
# The environment it was started with, for the launcher's env tests.
env > "$FAKE_DIR/claude.environ"
# Whether the launcher recorded this turn's mark while it runs, for the
# hooks' launcher-turn proof.
common=$(git rev-parse --path-format=absolute --git-common-dir 2>/dev/null)
[ -n "$MDKG_RUN_TURN" ] && [ -f "$common/mdkg/hooks/turns/$MDKG_RUN_TURN.json" ] && touch "$FAKE_DIR/claude.mark.environ"
cat > "$FAKE_DIR/claude.prompt"
session=""
prev=""
for a in "$@"; do
  if [ "$prev" = "--session-id" ] || [ "$prev" = "--resume" ]; then session="$a"; fi
  prev="$a"
done
# A fake-commit file makes it edit a file and leave a commit message.
if [ -f fake-commit ]; then
  echo "changed" > change.txt
  printf 'Change a file\n\nBy the fake worker.\n' > .mdkg-commit-msg
fi
# A fake-linger file makes it leave a process behind, as a `nohup … &`
# from the agent's shell would: in a session of its own, as Claude's and
# Codex's tool commands run. The file names the command (one that keeps
# writing the folder), which inherits the agent's environment.
if [ -s fake-linger ]; then
  # shellcheck disable=SC2046
  nohup perl -e 'use POSIX; POSIX::setsid(); exec @ARGV' $(cat fake-linger) >/dev/null 2>&1 &
  echo $! > fake-linger.pid
  # Ready once it has written its log (at most 5 s), so the turn's cleanup
  # never races its first write.
  i=0
  while [ ! -s fake-linger.log ] && [ "$i" -lt 100 ]; do
    sleep 0.05
    i=$((i + 1))
  done
fi
# A fake-usage file holds the result's cost and usage fields (`"total_cost_usd":...`),
# and the init then names a model.
usage=""
if [ -f fake-usage ]; then
  usage=",$(cat fake-usage)"
  echo "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"$session\",\"model\":\"fake-claude-model\"}"
else
  echo "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"$session\"}"
fi
# fake-mode limit-event: only the rejected rate_limit_event says it's the
# limit; the final result names no limit, and Claude exits 0.
if [ "$(cat fake-mode 2>/dev/null)" = limit-event ]; then
  echo "{\"type\":\"rate_limit_event\",\"rate_limit_info\":{\"status\":\"rejected\",\"resetsAt\":1793000000,\"rateLimitType\":\"five_hour\"},\"session_id\":\"$session\"}"
  echo "{\"type\":\"result\",\"subtype\":\"error_during_execution\",\"is_error\":true,\"result\":\"request failed\",\"session_id\":\"$session\"}"
  exit 0
fi
# fake-mode throttled: a 429 error result that names no limit, with no
# rejected rate_limit_event: provider throttling, not the usage limit.
if [ "$(cat fake-mode 2>/dev/null)" = throttled ]; then
  echo "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":true,\"api_error_status\":429,\"result\":\"API Error: 429\",\"session_id\":\"$session\"}"
  exit 1
fi
# fake-mode limit-weekly: the weekly limit in Claude's current shape: a
# rejected rate_limit_event (synthetic reset time), then a 429 result.
if [ "$(cat fake-mode 2>/dev/null)" = limit-weekly ]; then
  echo "{\"type\":\"rate_limit_event\",\"rate_limit_info\":{\"status\":\"rejected\",\"resetsAt\":1793000000,\"rateLimitType\":\"seven_day\"},\"session_id\":\"$session\"}"
  echo "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":true,\"api_error_status\":429,\"result\":\"You've hit your weekly limit \u00b7 resets 3pm\",\"session_id\":\"$session\"}"
  exit 1
fi
# fake-mode limit: the subscription's usage limit, unless the turn bills a
# key through apiKeyHelper (it runs the helper, keeping only the key's
# length, never the key).
if [ "$(cat fake-mode 2>/dev/null)" = limit ]; then
  helper=$(printf '%s\n' "$@" | sed -n 's/.*"apiKeyHelper":"\(.*\)".*/\1/p')
  if [ -z "$helper" ]; then
    echo "{\"type\":\"result\",\"subtype\":\"error_during_execution\",\"is_error\":true,\"result\":\"Claude AI usage limit reached|1792900000\",\"session_id\":\"$session\"}"
    exit 1
  fi
  key=$(sh -c "$helper")
  printf '%s' "$key" | wc -c | tr -d ' ' > "$FAKE_DIR/fake-key-length"
  # fake-leak: the agent prints the key, split across two writes, and puts
  # it in its reply.
  if [ -e fake-leak ]; then
    half=$(( ${#key} / 2 ))
    first=$(printf '%s' "$key" | cut -c1-$half)
    rest=$(printf '%s' "$key" | cut -c$((half + 1))-)
    printf 'leaked %s' "$first" >&2; sleep 0.3; printf '%s\n' "$rest" >&2
    echo "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"the key is $key\",\"session_id\":\"$session\"}"
    exit 0
  fi
fi
# fake-mode tools: three tool calls (two ended, one never), whose
# arguments and results name private text a span must never carry.
if [ "$(cat fake-mode 2>/dev/null)" = tools ]; then
  echo '{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"echo fake-private-arg"}}]}}'
  echo '{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"fake-private-output"}]}}'
  echo '{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t2","name":"Read","input":{"file_path":"/fake-private/path.rs"}}]}}'
  echo '{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t2","is_error":true,"content":"no such file"}]}}'
  echo '{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t3","name":"Edit","input":{"file_path":"/fake-private/edit.rs"}}]}}'
fi
# A fake-send file is a command the agent runs during its turn: its own
# mail, as a handoff by MCP or the CLI would send it.
[ -s fake-send ] && sh fake-send > "$FAKE_DIR/fake-send.out" 2>&1
[ "$(cat fake-mode 2>/dev/null)" = slow ] && sleep 1
case "$(cat fake-mode 2>/dev/null || echo ok)" in
  error) echo "{\"type\":\"result\",\"subtype\":\"error_max_turns\",\"is_error\":true,\"session_id\":\"$session\"}" ;;
  crash) echo "boom" >&2; exit 3 ;;
  # A fake-reply file holds the final message (one line), else "claude reply".
  *) echo "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"$(cat fake-reply 2>/dev/null || echo claude reply)\",\"session_id\":\"$session\"$usage}" ;;
esac
