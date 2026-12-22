# Security

## Default Credentials

The following default credentials are **intentional** and documented:

- **SSH over the USB cable**: root / `ridiculous` on port 2222, always. It is the way back in, and only the cable reaches it
- **WiFi AP**: `Invoke-XXXX` / `ridiculous` (SSID is unique per device, derived from MAC)

The WiFi password is the same for all devices running Encore. The SSID varies per device. The device is designed for
use on trusted local networks. Don't expose your Invoke to the internet.

## SSH

A new speaker accepts nobody over the network until its owner sets a password in the dashboard. Setting, changing or removing it takes a long press of the Bluetooth button on the speaker, because the dashboard itself has no login. Only a salted hash is stored.

Speakers that ran Encore before this was introduced keep accepting root / `ridiculous`, the password every speaker used to have, until the owner sets another one or resets the speaker. The dashboard warns about it. This is intentional, so that nobody loses access by updating.

Each speaker also makes its own SSH host key. It is used from the first restart after it was made. Until then the speaker uses the key from the stock firmware, which is the same on every speaker and public.

A password of its own protects SSH only. Anyone on the network can still install firmware through the dashboard, and that gives full control as well.

## TLS Certificates

Each speaker makes its own HTTPS certificate at first boot, so no certificate or key is shared between devices. A spare certificate and key are created on your machine when you build the firmware (`build/tls/`, see the [build guide](../docs/build-guide.md#tls-fallback-pair)). The speaker uses them only if it cannot make its own. They are never committed or published. Browsers do not trust either one until you install the speaker's CA from `/ca.crt`.

## Reporting Vulnerabilities

If you find a security issue beyond the intentional defaults above, please
**do not open a public issue**. Instead, use GitHub's private vulnerability
reporting:

1. Go to the Security tab on this repository
2. Click "Report a vulnerability"
3. Describe the issue

You'll get a response within a few days.
