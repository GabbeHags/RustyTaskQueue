# Installing Rusty Task Queue (`rtq`)

- [Install from a GitHub release](#install-from-a-github-release)
- [Build from source](#build-from-source)
- [Update](#update)
- [Update from a copy of the repository](#update-from-a-copy-of-the-repository)

## Install from a GitHub release

A release has a program for Windows and one for Linux, both for x86_64, so you
need neither Rust nor the code. The Linux program needs Ubuntu 24.04 or another
system with glibc 2.39 or newer. If no release is listed under
[releases](https://github.com/GabbeHags/RustyTaskQueue/releases), or yours is
another system, [build from source](#build-from-source).

On Windows, in PowerShell, this puts `rtq.exe` in `~\.cargo\bin`; any other folder
on your `PATH` will do:

```powershell
$url = "https://github.com/GabbeHags/RustyTaskQueue/releases/latest/download/rtq-x86_64-windows.exe"
New-Item -ItemType Directory -Force "$HOME\.cargo\bin" | Out-Null
Invoke-WebRequest $url -OutFile "$HOME\.cargo\bin\rtq.exe"
Invoke-RestMethod "$url.sha256"
Get-FileHash "$HOME\.cargo\bin\rtq.exe"
```

The last two commands print the checksum of the release and of your file, which
have to be the same, apart from capitals.

On Linux:

```sh
url=https://github.com/GabbeHags/RustyTaskQueue/releases/latest/download
curl -fLO "$url/rtq-x86_64-linux" -fLO "$url/rtq-x86_64-linux.sha256"
sha256sum -c rtq-x86_64-linux.sha256
install -D -m 755 rtq-x86_64-linux ~/.local/bin/rtq
```

Check that it works, in a new terminal:

```powershell
rtq --version
```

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

This downloads the latest release, waits for the running task to finish, replaces
the program and starts it. It needs no other program. For the newest code on `main`, released or not:

```powershell
rtq update --dev
```

`--dev` builds that code, so it needs what [building from source](#build-from-source)
needs, apart from a copy of the code. Waiting tasks, settings, history and logs are
kept. See [Updating rtq](guide.md#updating-rtq).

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
