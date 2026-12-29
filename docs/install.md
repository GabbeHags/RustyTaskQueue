# Installing Rusty Task Queue (`rtq`)

- [Install from a GitHub release](#install-from-a-github-release)
- [Build from source](#build-from-source)
- [Update](#update)
- [Update from a copy of the repository](#update-from-a-copy-of-the-repository)

## Install from a GitHub release

A release has no program to download: it is built on your computer, so you need
what [building from source](#build-from-source) needs, but no copy of the code.
Take the tag of the release you want from the
[releases](https://github.com/GabbeHags/RustyTaskQueue/releases), and put it in
place of `v0.1.0`:

```powershell
cargo install --git https://github.com/GabbeHags/RustyTaskQueue --tag v0.1.0 --locked rtq
```

If no release is listed there, [build from source](#build-from-source).

## Build from source

You need:

- [Git](https://git-scm.com/downloads).
- [Rust](https://rustup.rs/) 1.101 or newer. If you already have Rust, run
  `rustup update stable`.
- A linker. On Windows, the Rust installer offers to install the Visual Studio
  build tools. On Linux, install your distribution's C build tools, such as
  `build-essential` on Debian and Ubuntu.

Get the code and install it:

```powershell
git clone https://github.com/GabbeHags/RustyTaskQueue.git
cd RustyTaskQueue
cargo install --path .
```

This builds everything and puts `rtq` in Cargo's `bin` folder (`~/.cargo/bin`).
The Rust installer adds that folder to your `PATH`. Open a new terminal and check
that it works:

```powershell
rtq --version
```

## Update

```powershell
rtq update
```

This builds the latest release, waits for the running task to finish, replaces
the program and starts it. For the newest code on `main`, released or not:

```powershell
rtq update --dev
```

Waiting tasks, settings, history and logs are kept. Looking up the latest release
takes `curl`, which Windows and most other systems come with. See
[Updating rtq](guide.md#updating-rtq).

## Update from a copy of the repository

Use these steps to install your own changes, or to update an `rtq` that has no
`update` command yet.

A running `rtq` keeps its program file locked, so it has to be stopped first.
`rtq stop --for-update` waits for the running task to finish, and no other task
starts meanwhile. Tasks that are added during the update are kept, and do not
start `rtq` again; see [Updating rtq](guide.md#updating-rtq).

An `rtq` from before this does not know `--for-update`. For that one update, wait
until `rtq list` shows no running task, stop it with `rtq stop`, and finish with
`rtq start`.

In your copy of the repository:

```powershell
rtq stop --for-update
git pull
cargo install --path .
rtq start --end-update
```

Your settings, history and logs are kept. Waiting tasks stay in the queue.
