# Contributing to HomeCast

HomeCast is a Windows app that sends PC audio to AirPlay speakers and can receive AirPlay as a speaker.

## Before you change code

1. Read the [README](README.md) and [setup guide](docs/SETUP.md).
2. Build with `cargo run --locked --release -p homecast`.
3. Run `cargo test --locked --workspace`.
4. If you change playback, pairing, or capture, test on a real speaker when you can. A HomePod is the best check.

Keep user-facing text plain. Put protocol detail in code comments only when it helps the next person working on that file.

## License

By contributing, you agree that your contributions are licensed under GPL-2.0-only, the same license as HomeCast.
