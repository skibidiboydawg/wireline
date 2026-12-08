# Wireline

A lightweight desktop app for private messaging, voice calls, and 720p screen sharing.

- **Messaging:** Direct messages, group chats, typing indicators, message editing/deletion, image sharing, and friend requests.
- **Voice & Screen Sharing:** Low-latency Opus voice calls and 720p30 screen sharing relayed through the server so user IP addresses are never exposed.
- **Cross-Platform:** Native desktop client for Windows and Linux (Arch & Linux Mint/Ubuntu).
- **Off-database images:** Chat images and avatars are validated, metadata-stripped and re-encoded by the relay, then hosted on ImgBB so they never consume PostgreSQL storage.

## Install

### Windows
- **Web Installer:** Run `Wireline-WebSetup.exe` from [Releases](https://github.com/skibidiboydawg/wireline/releases/latest).
- **Offline Installer:** Run `Wireline-Setup.exe` from [Releases](https://github.com/skibidiboydawg/wireline/releases/latest).

### Linux (Arch / Linux Mint / Ubuntu)
```bash
curl -fsSL https://raw.githubusercontent.com/skibidiboydawg/wireline/main/linux/install.sh | bash
```
Or build from source:
```bash
git clone https://github.com/skibidiboydawg/wireline.git
cd wireline
bash linux/build-and-install.sh
```

## Self-hosting

The relay needs a PostgreSQL database (Neon recommended) and a signing secret:

| Variable | Required | Purpose |
|---|---|---|
| `DATABASE_URL` | yes | Pooled Postgres connection string |
| `DATABASE_URL_UNPOOLED` | recommended | Direct connection used for migrations |
| `JWT_SECRET` | yes | 32+ random bytes for session tokens (`openssl rand -hex 32`) |
| `IMGBB_API_KEY` | optional | Hosts chat images and avatars off-database ([api.imgbb.com](https://api.imgbb.com/)) |
| `PORT` | optional | Listen port (default 7860) |

Without `IMGBB_API_KEY` the app still runs: chat image uploads return `503` and avatars stay as small blobs inside Postgres. With a key, both are re-encoded (EXIF/GPS stripped) and hosted on ImgBB, leaving only URLs in the database. Copy `.env.example` to `.env.local` and fill it in, then run `cargo run -p skypeline-server`.
