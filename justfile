test:
    cargo test --locked --all-targets

test-updater:
    cargo test --locked update

test-runners:
    bash scripts/test-runners.sh

test-runners-host:
    cargo test --locked vm_reconciles_lxc_lifecycle_idempotently -- --ignored --test-threads=1
