# Frequently asked questions

Find out what the MIT license covers, when you need an account, where session data lives, and how to reconnect after an upgrade.

## Is OpenBitFun open source? What costs extra?

The core code is available under the [MIT License](https://github.com/openBitFun/OpenBitFun/blob/main/LICENSE). Bundled components have their own [license notices](https://github.com/openBitFun/OpenBitFun/blob/main/THIRD_PARTY_NOTICES.md). Model providers and hosted services set their own terms. Check your provider’s pricing and quota before running a large task.

## Do I need an account or a server?

You can work locally or open an SSH or Docker workspace without an OpenBitFun account. You still need access to the model and workspace you choose. To control your computer through the official phone app or [browser](https://super.openbitfun.com/), sign in on both devices. The official service handles the connection without requiring you to deploy a server.

## Where do my files and conversations live?

The host that owns a session stores its history. Project files live in the selected workspace. Remote clients read this data on demand, so keeping a separate backup is important.

Device-control messages use end-to-end encryption. Hosted services process account, device, and routing information. Model requests, messaging bots, and published Pages have separate data flows. See the [connection and privacy FAQ](https://github.com/openBitFun/OpenBitFun/blob/main/src/apps/relay-server/FAQ.md) for details.

## What carries over from 1.x?

Version 2.0 can read saved sessions, workspaces, and settings from 1.x. Remote control requires 2.0 on both ends. [Update both devices](https://openbitfun.com/download) and sign in again using the same account. Legacy relay invitations no longer pair devices.

## Why is my computer missing from the device list?

Check that the host is awake, connected, running Desktop or the CLI daemon, and allowing remote control. Then check how you signed in. GitHub and email verification create separate accounts even when the email addresses match. Use the same sign-in method on both devices and reopen the [device list](https://playbook.openbitfun.com/capabilities/feature.remote-connect/).
