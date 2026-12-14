#!/usr/bin/env bash
# Regenerates docs/commands.md from the CLI's own --help. The test
# crates/mdkg-cli/tests/commands_doc.rs fails when the file is stale.
set -euo pipefail
case "${1:-}" in
    -h|--help)
        echo "Usage: scripts/commands-doc.sh [-h|--help]"
        echo "Regenerate docs/commands.md from the mdkg CLI help."
        exit 0
        ;;
esac
cd "$(dirname "$0")/.."
MDKG_WRITE_COMMANDS_DOC=1 cargo test --quiet -p mdkg --test commands_doc
echo "wrote docs/commands.md"
