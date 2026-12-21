<h1 align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="./assets/logo-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="./assets/logo.svg" />
    <img src="./assets/logo.svg" alt="Kairos logo" width="110" />
  </picture>
  <br />
  Kairos
</h1>
<h3 align="center">Track your coding time in the AI era</h3>
<div align="center">
  <a href="https://kairos.hackclub.com"><img alt="Website" src="https://img.shields.io/badge/web-kairos.hackclub.com-3a33a3?style=flat"></a>
  <a href="https://github.com/hackclub/kairos/releases/latest"><img alt="GitHub Release" src="https://img.shields.io/github/v/release/hackclub/kairos?logo=github&label=Latest%20Release"></a>
  <a href="https://github.com/hackclub/kairos/stargazers"><img alt="GitHub Stars" src="https://img.shields.io/github/stars/hackclub/kairos?style=flat&logo=github&label=Stars&color=yellow"></a>
  <a href="LICENSE"><img alt="License" src="https://img.shields.io/github/license/hackclub/kairos?label=License"></a>
</div>

<br />

<img src="./assets/dashboard.png" alt="The Kairos dashboard" />

Normal time trackers fall apart once you use an AI agent. Either they miss all the time you spend writing prompts, reading diffs, and testing your app, or they count only 20 minutes of Claude looping while you're on your phone.

Kairos splits every session into **focus time** (you actually working) and **agent time** (the AI running on its own).

## Features

- **Focus time vs. agent time**: counts prompting, reading replies, editing code, terminal, and testing separately from unattended agent runs.
- **Works with your AI tools**: reads session logs from Claude Code, Codex, Cursor, GitHub Copilot, Antigravity, Gemini CLI, Cline, Roo Code, Kilo, opencode, T3 Code, Amp, Freebuff, Qwen Code, Pi, Hermes Agent, and fx, plus any editor or terminal.

> [!TIP]
> **Already using Hackatime/WakaTime?** You don't need to switch, Editor heartbeats pass through Kairos and get forwarded right back to Hackatime (or wherever they went before) so you can use both just fine!


## Install

Installs for your user only and it starts on login, during installation it will open your browser to link your Hack Club account, once it's done, open a new terminal afterward to use `kairos` :)

**Windows (PowerShell)**
```powershell
irm https://kairos.hackclub.com/install.ps1 | iex
```

**macOS & Linux**
```sh
curl -fsSL https://kairos.hackclub.com/install.sh | sh
```

## How it works

`kairosd` is a tiny Rust daemon that watches local coding signals: AI tool logs, WakaTime/Hackatime editor heartbeats, terminal activity, and optional `localhost` browser testing. It syncs only the metadata needed to add up your hours, keeping active focus time separate from unattended agent runs.

## For Hack Club programs

Running a Hack Club program (e.g a YSWS) or building an app that reads coding time from Hackatime? Kairos implements Hackatime's public read API, so switching is mostly pointing your base URL at `https://kairos.hackclub.com/api/v1` with an API key. If someone also codes on another computer with only Hackatime (or hasn't installed Kairos yet), Kairos merges their Hackatime hours and deduplicates overlaps automatically. For full API docs, go to -> [kairos.hackclub.com/docs](https://kairos.hackclub.com/docs).

## Privacy

Kairos is built by privacy nerds, so we care a lot about keeping your stuff on your machine. The only things sent to the server are the bare minimum to add up your hours: timestamps, counts, project names, in-project file paths, and the names of supported AI apps you use, + country/ISP on uploads and optional token/model counts if you enable token stats. Your code, prompts, AI replies, window titles, URLs, and keystrokes never leave your computer, and Kairos never takes screenshots. If you haven't had a coding app open for a few minutes, it stops checking whether you're at your computer until you open one again.

- `kairos exclude <folder>` ignores a folder completely.
- `kairos pause [30m|1h|2h|tomorrow]` / `kairos resume` pauses and resumes tracking anytime.
- `kairos uninstall` removes Kairos (and only the plugins it installed) while keeping your local data.

## Working on another machine over ssh or mosh

Agents running on a Linux server you reach with plain `ssh` or `mosh` from a terminal on this computer count too, in tmux or not: Claude Code, Codex, Antigravity, OpenCode and Kilo. This computer still decides when you're working (the window in front, your keyboard and mouse). While a terminal's ssh or mosh is connected to the server, kairosd asks the server, in the background, which programs that login runs: it finds the login by ssh's port or mosh's, or, behind a router or a shared ssh connection, by the terminal you typed in last. Every few seconds it also copies over ssh the new lines of the agents' logs, the changed blocks of OpenCode's and Kilo's databases, and each repo's `.git/config` (for project names). No network drive is mounted, so a server that goes away never hangs anything or puts up a dialog, and logs untouched for three days are emptied from the copy.

Run `kairos remote add HOST` (needs a key that signs in without a password prompt). It lists the server in `remotes.json` and offers to stop Kairos on the server (it would count the same agent time again). Neither the server nor your shell needs any other setup. `kairos remote remove HOST` undoes it.

Nothing new leaves your computer: what the server reports is only used to class the window and read the logs, like the processes and logs kairosd reads here.

## Self-hosting

Copy `deploy/.env.example` to `deploy/.env`, fill it in, and run `deploy/deploy.sh`. It builds the server and starts it with Postgres via Docker Compose. Sign-in uses Hack Club Auth.

## Development

Rust everywhere. Server pages are plain HTML, CSS, and JS with no framework.

```text
crates/core       events, credit rules, AI tool log readers
crates/agent      kairosd background daemon
crates/cli        kairos CLI
crates/server     web app and API
crates/sim        simulated users for testing credit rules
crates/release    signs release builds
extension/        optional localhost browser extension
packaging/        install scripts, GNOME Shell extension
```

```sh
KAIROS_TEST_DATABASE_URL=postgres://user:pass@localhost/db cargo test --workspace
```

Server tests spin up a fresh schema per test in that database.

## License

[AGPL-3.0](LICENSE)