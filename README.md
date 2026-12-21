# Hearthsound

Hearthsound is a self-hostable music server written in Rust. It serves your own
music library and is designed to play any song on demand: when you search for a
song that is not on the server yet, Hearthsound fetches it through a plugin you
choose, then plays it and keeps it. Search, metadata, artwork, downloading,
scrobbling and other integrations are all plugins, so you decide which outside
services your server talks to. Hearthsound speaks the Subsonic and OpenSubsonic
APIs, so existing Subsonic clients can connect to it, and includes a first-party
web client.

## Install

Hearthsound v0.1.7 is the first release with installable artifacts.

The quickest way to try it is the container image, which bakes its data and
storage paths at `/data` and `/storage`:

```sh
docker run -p 4327:4327 \
  -v hearthsound-data:/data \
  -v hearthsound-storage:/storage \
  ghcr.io/hearthsound/hearthsound:latest
```

To run a stack that also carries an acquisition backend, see
[packaging/compose.yml](packaging/compose.yml). Packages, an AUR PKGBUILD,
prebuilt binaries and a Helm chart are documented at
<https://hearthsound.app/docs/install/>.

After the first start the server logs a setup link; open it in a browser to
create the first administrator account.

## Disclaimer

Hearthsound is a music server and plugin host. It does not include, host, or
distribute any music. Plugins connect Hearthsound to services and tools that you
install and configure yourself. You are responsible for complying with the laws
of your jurisdiction and the terms of the services you use. First-party plugins
only integrate with openly distributed software (such as slskd, Lidarr, and
yt-dlp) and never circumvent DRM.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md).

## Security

Please report vulnerabilities privately as described in
[SECURITY.md](SECURITY.md).

## License

Hearthsound is licensed under the GNU Affero General Public License v3.0 or
later. See [LICENSE](LICENSE).
