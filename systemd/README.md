# systemd units — sidecars

User-mode units. Install pattern matches the existing
`scripts/install-autostart.sh` flow (units land in `~/.config/systemd/user/`,
no root required).

## Browser work

There is no browser unit. The Playwright sidecar (Xvfb + Chromium + Python)
was retired: Jarvis drives the owner's real, signed-in Chrome through
TabAgent, which Jarvis never starts or stops. See `docs/TABAGENT.md`.

## Renderer sidecar (Remotion)

| Unit | Description |
|------|-------------|
| `augmentagent-renderer.service` | Node sidecar (`sidecars/renderer/server.mjs`) — Unix socket at `${XDG_RUNTIME_DIR}/augmentagent/renderer.sock`. No Xvfb/Chromium dep; Remotion manages its own headless Chrome Headless Shell. |

```bash
mkdir -p ~/.config/systemd/user
cp systemd/augmentagent-renderer.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now augmentagent-renderer.service
systemctl --user is-active augmentagent-renderer
```

Run `sidecars/renderer/setup.sh` first (installs node_modules + Chrome
Headless Shell). Design + roadmap: `docs/REMOTION.md`.

## Fetch and WhatsApp sidecars

Run `sidecars/fetch/setup.sh` and `sidecars/wa-sidecar/setup.sh` before
installing their units. Each job keeps its socket in the private user runtime
directory. Fetch keys, if used, go in the owner-private
`~/.config/augmentagent/fetch.env` described in `docs/MACOS-SIDECARS.md`.

```bash
cp systemd/augmentagent-fetch.service systemd/augmentagent-wa-sidecar.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now augmentagent-fetch.service augmentagent-wa-sidecar.service
systemctl --user status augmentagent-fetch.service augmentagent-wa-sidecar.service
```
