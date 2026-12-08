# Corky Telegram Bot

A Telegram bot that uses ZMQ for inter-process communication, allowing other applications to send messages through the bot to Telegram chats. The bot acts as a bridge between your services and Telegram, enabling automated notifications and messages from your systems to Telegram users or groups.

This bot has been tested and is compatible with [corky-service-zmq](https://github.com/Bwahharharrr/corky-service-zmq).

## Installation

Configure your bot token and chat IDs in `~/.corky/config.toml` under `[telegram]`. From this checkout, run the following command with the Qubes-aware version of the Corky CLI installed.

```sh
corky install
```

The `./install.sh` wrapper runs the same command. Corky builds the release with Cargo's cache and installs the executable at `/usr/local/bin/corky-telegram`. Run the command again to deploy source changes.

Rustup selects the version in `rust-toolchain.toml` for this checkout. The first build can download the compiler and dependencies. Later qube starts use the installed executable.

On a systemd AppVM where QubesDB reports `AppVM` and `rw-only`, Corky writes the service unit to `/usr/local/lib/systemd/system` and checks the executable boot hook at `/rw/config/rc.local.d/corky-telegram.rc`. Reinstallation repairs a missing or outdated hook. Each qube start runs the installed binary. Preview an installation with `corky install --dry-run`. [QubesDB guest settings](https://doc.qubes-os.org/en/latest/developer/debugging/vm-interface.html#keys-exposed-by-dom0-to-vm) · [Qubes startup scripts](https://doc.qubes-os.org/en/latest/user/advanced-topics/config-files.html#qubes-specific-vm-config-files)

## Uninstallation

```sh
corky uninstall
```

The `./uninstall.sh` wrapper runs the same command. Uninstall stops and disables the service, then removes the installed binary, its service unit and its Qubes boot hook. Your bot configuration and delivery receipts stay in your home directory.

## Service Management

The bot retries startup if its configuration or receipt file is temporarily unavailable. Telegram polling and the ZMQ connection recover independently. An unexpected dispatcher or listener exit causes a failure exit so a service manager can restart the process. A normal systemd stop gives pending messages and partial albums up to 20 seconds to finish.

For continuous restart on this Qubes AppVM, the local systemd drop-in at `/usr/local/lib/systemd/system/corky-telegram.service.d/50-restart.conf` contains the settings below. It survives qube restarts and reinstalls. An explicit `systemctl stop` still stops the service.

```ini
[Unit]
StartLimitIntervalSec=0

[Service]
Restart=always
RestartSec=5s
```

### User-Level Service

If you installed as a user-level service:

```bash
# Check status
systemctl --user status corky-telegram.service

# Start service
systemctl --user start corky-telegram.service

# Stop service
systemctl --user stop corky-telegram.service

# Restart service
systemctl --user restart corky-telegram.service

# View logs (follow mode)
journalctl --user -u corky-telegram.service -f

# View all logs
journalctl --user -u corky-telegram.service

# View recent logs
journalctl --user -u corky-telegram.service -n 50
```

### System-Level Service

If you installed as a system-level service:

```bash
# Check status
sudo systemctl status corky-telegram.service

# Start service
sudo systemctl start corky-telegram.service

# Stop service
sudo systemctl stop corky-telegram.service

# Restart service
sudo systemctl restart corky-telegram.service

# View logs (follow mode)
sudo journalctl -u corky-telegram.service -f

# View all logs
sudo journalctl -u corky-telegram.service

# View recent logs
sudo journalctl -u corky-telegram.service -n 50
```

## ZMQ Communication

The bot uses ZMQ for inter-process communication with the following characteristics:

- Uses a DEALER socket in the Rust application to receive messages
- Expects messages in the format:
  ```
  socket.send_multipart([str.encode(destination), str.encode(msg)])
  ```
  Where `msg` is a JSON-encoded array: `[status, action, data]`
  
- The `data` component should contain:
  - `text`: The message text to send
  - `chat_id` (optional): Specific chat ID to send the message to
  - `subscriber_list` (optional): Name of a subscriber list to send the message to
  - `image_path` (optional): Path to an image file to send with the message

- If neither `chat_id` nor `subscriber_list` is specified, the message will be sent to the owner's chat ID

For examples of how to send different types of messages to the bot, see the included `test.py` script. This script demonstrates sending messages to specific chat IDs, subscriber lists, and more.

Run the optional sender with its pinned PyZMQ dependency in a project virtual environment.

```sh
python3 -m venv .venv
.venv/bin/python -m pip install -r requirements-dev.txt
.venv/bin/python test.py --help
```

Once the environment exists, `./test.py` also uses it when launched from the system Python.

The bridge expects a separately running broker at `telegram.zmq_endpoint` (default `tcp://127.0.0.1:6565`). Telegram commands work while the broker is offline. The sender reports submission to the broker. To confirm delivery, include a stable `delivery_id` on a single text message or a photo with a caption and an explicit chat ID and wait for its `delivery_ack`. Retry an unacknowledged message with the same ID, caption, recipient and immutable image filename. Photo receipts include the Telegram message ID and image filename.

ZMQ frames can be up to 128 KiB. The bridge processes up to 16 deliveries concurrently. When all 256 partial-album slots are occupied, the bot sends photos for new albums individually.

The bot keeps acknowledged deliveries in `~/.corky/telegram-delivery-receipts.jsonl` by default. It builds a temporary disk-backed index when it starts. Keep space available on the receipt volume as the history grows. A crash between Telegram accepting a message and the local receipt reaching disk can still produce a duplicate on replay. Fire-and-forget sends and partial photo albums are held in memory.

## Configuration

The bot is configured through the `~/.corky/config.toml` file. You can edit this file at any time:

```bash
nano ~/.corky/config.toml
```

After changing the configuration, restart the service for changes to take effect:

```bash
# For user-level service
systemctl --user restart corky-telegram.service

# For system-level service
sudo systemctl restart corky-telegram.service
```
