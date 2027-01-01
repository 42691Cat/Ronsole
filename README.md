# Ronsole

A lightweight Wayland terminal emulator with tabs, written in Rust.

## Features

- Native Wayland support
- Multiple tabs
- Split panes
- Clipboard integration
- Adjustable font zoom
- Lightweight and fast

## System Requirements

Ronsole requires:

- Linux with a **Wayland compositor**. X11 is not supported.
- Rust **1.100.1 or newer**.
- A C toolchain (GCC or Clang).
- A supported shell.

### Required Wayland protocols

The following compositor protocols are recommended. Missing protocols are handled gracefully, but some functionality may be unavailable:

| Protocol | Functionality |
|---|---|
| Primary selection | Middle-click paste |
| Data device | System clipboard integration |

### Shell
Ronsole uses the following shell selection order:
1. `fish`, if installed.
2. `$SHELL`, if set.
3. `/bin/sh` as a fallback.
For the intended experience, installing Fish is recommended.

# Installation
Install fish (recommended):
```
sudo apt install -y build-essential curl fish
```
And then grab the binary from releases and run it
If ur system is ARM pick the ARM binary

# Uninstalling
To uninstall run the shell script ronsole-uninstall.sh
This shell script is located in ur documents folder

## Building from source

### Dependencies

#### Ubuntu / Debian and derivatives

Install the required dependencies:

    sudo apt update
    sudo apt install -y build-essential curl fish

Install Rust using rustup:

    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
    source "$HOME/.cargo/env"
    rustup update stable
    rustup default stable

#### Arch Linux and derivatives

Install the required dependencies:

    sudo pacman -S --needed base-devel rustup fish

Configure Rust:

    rustup default stable
    rustup update stable

#### Fedora

Install the required dependencies:

    sudo dnf install gcc gcc-c++ make curl fish

Install Rust using rustup:

    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
    source "$HOME/.cargo/env"
    rustup update stable
    rustup default stable

### Build and install

From the repository root:

```bash
# Build Ronsole
cargo build --release
```

## Verify Dependencies
Check that Rust and Cargo are installed:
```sh
rustc --version
cargo --version
```
Make sure Rust is version `1.100.1` or newer.
Check that a C compiler is available:
```sh
gcc --version
```
Check that your desktop session uses Wayland:
```sh
echo "$XDG_SESSION_TYPE"
```
The output should be:
```text
wayland
```

## Running
Run Ronsole directly from the project directory:
```sh
./target/release/Ronsole
```

## Keyboard Shortcuts

| Shortcut | Action |
|---|---|
| `Ctrl + Shift + T` | Open new tab |
| `Ctrl + Shift + W` | Close pane |
| `Ctrl + Shift + E` | Split right |
| `Ctrl + Shift + O` | Split down |
| `Ctrl + Shift + C` | Copy |
| `Ctrl + Shift + V` | Paste |
| `Ctrl + Tab` | Switch to next tab |
| `Ctrl + Mouse Wheel` | Zoom in/out |
| Right-click | Open context menu |

## Troubleshooting

### Rust version is too old
Update Rust:

```sh
rustup update stable
rustup default stable
```

Verify the installed version:

```sh
rustc --version
```

### `cargo` or `rustc` command not found
Reload the Rust environment:
```sh
source "$HOME/.cargo/env"
```
If this does not work, restart your terminal.

### Ronsole does not start
Make sure you are running a Wayland session:
```sh
echo "$XDG_SESSION_TYPE"
```

Ronsole does not support X11.

### No system clipboard
Your Wayland compositor must support the data-device protocol for system clipboard integration.

### Middle-click paste does not work
Your Wayland compositor must support primary selection.

---

## License

See [LICENSE](LICENSE) for license information.
