# Contributing

## Setup

```bash
cp .env.example .env   # placeholders only
cargo build
```

## Checks

```bash
cargo test
cargo clippy --all-targets -- -D warnings
```

This is market-data/paper-trading research software. It does not place
real orders.
