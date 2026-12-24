<p align="center"><img src="assets/logo/app-256.png" width="96" alt=""></p>

# Shuttle

A simple desktop SSH client for Windows, macOS and Linux, built with Rust. One window for your servers, their terminals and their files.

**[Download the latest version](https://github.com/vcmkrtchyan/shuttle/releases/latest)**

## Features

**Connections**
- Uses your `~/.ssh/config` as the server list, and your existing SSH keys
- Search your servers, or type `user@host:port` for a quick connection
- Asks before trusting a new host key, and warns when one changes
- Never saves passwords or key passphrases

**Terminal**
- As many tabs as you like, also several to the same server, with names you can change
- Full colour, mouse support, and programs like vim, htop and tmux
- Search through the scrollback
- Ctrl+click to open links
- Ctrl+C copies when text is selected, Ctrl+V pastes

**Files**
- File panel next to the terminal, over the same connection
- Upload, download, rename, move, delete and change permissions
- Drop files in to upload them
- Edit remote files in your own editor; every save is uploaded
- Save protected files with sudo
- Follow the terminal's current folder, or a log file in its own tab
- Show or hide hidden files

**Servers at a glance**
- CPU, memory, disk, network and load of the connected Linux server
- Optional health checks for saved servers
