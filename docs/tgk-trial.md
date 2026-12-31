# TGK trial

The optional Unix build sends the System ridges (including a selected federation
host) and Activity city as compressed inline RGB through [TGK](https://github.com/terminal-graphics/tgk).
Systemscape still owns the camera, geometry, keyboard input and terminal text.
The comparison table, flat views, alerts and exported recordings use ANSI.
The default build and ordinary invocations stay on the original renderer.

## Try it

Use Rust 1.100 or newer and a true-colour terminal with Kitty graphics and
Unicode placeholder support. In tmux, check that the window allows passthrough
and that the outer client advertises RGB. Run the trial in the visible pane.

```sh
cargo build --release --locked --features tgk
scripts/tgk-trial.sh system
scripts/tgk-trial.sh activity
```

Enter starts the probe. Read the last line for the selected renderer. Press
`f` to switch views, then `q` to return to the launcher. Enter `a` to compare
the same demo in ANSI. Enter `q` at the launcher to close it. For direct use,
prefix the interactive command with `SYSTEMSCAPE_RENDERER=tgk`.

The probe runs once, on first focus between input polls. A missing inline reply,
disabled passthrough or a canvas wider than 297 columns falls back to ANSI.
A positive reply alone cannot verify correct placeholder display. If the
scene appears blank or the client changes, quit and restart the trial.
The renderer uploads full frames with a single reusable image ID. Each
placement uses 4 by 8 samples per cell. Text interrupts the placeholder runs
so tmux can still capture labels. Image data itself is absent from text captures.

## Local observations

Kitty 0.51.1 under Xvfb, tmux 3.3a, 115 by 32 cells, Rust 1.101,
tgk-term and tgk-protocol 0.2.1. Inspected screenshots of both animated demos,
flat views and return to 3D. Verified System after switching tmux windows
and resizing to 95 by 28. An early debug capture showed labels alone.
The release captures showed the scenes. Check for flicker during longer use.

| Demo | ANSI bytes | TGK bytes |
| --- | ---: | ---: |
| System | 3,756,319 | 3,642,963 |
| Activity | 1,159,249 | 1,435,920 |

Kitty recorded the bytes from tmux during separate short runs with identical
timing (four seconds, toggle flat, one second, return, one second, quit).
These totals include startup, terminal controls and the view switches.
Frame counts and synthetic data can vary. They do not establish sustained
throughput, frame rate or CPU cost.

## Before rollout

Check each actual attachment path in the foreground, especially a browser
or SSH relay. Confirm the status, scene, labels, resizing, returning after
detach, keyboard controls and cleanup. Compare CPU and link traffic over a
longer interval at the deployed pane sizes. Keep ANSI for clients that fail
these checks. Removing the environment variable and restarting restores ANSI.
Neither deployment needs a configuration change for this trial.
