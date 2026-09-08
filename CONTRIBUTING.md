# Contributing to airplay-sender

This is currently a personal low-latency AirPlay sender project for the author's use (Windows → HomePod).

## Philosophy

- We stand on the shoulders of giants: **airplay2-rs** (protocol + jitter engineering) and **AirSend** (Windows real-time + WASAPI integration).
- All major decisions must be justified against the approved plan in `research/plan.md`.
- Latency and audio quality are the #1 and #2 priorities. Convenience and UI polish come after a working, stable core.

## Before Opening a PR

1. Read the plan (especially the "Proven Strategies" and "Verification" sections).
2. Run the latency/glitch verification steps on real hardware (HomePod preferred).
3. Prefer extending or contributing back to the upstream projects when possible.

## Development Setup

See the top-level README and `research/plan.md` for the current recommended workflow.

## License

By contributing, you agree that your contributions will be licensed under the GPL-2.0-only license of the project.

## Code of Conduct

Be excellent to each other. This is audio engineering — precision and humility matter.
