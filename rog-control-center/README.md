# ROGALOG

## Keyboard backlight feedback

ROG Control Center can display brightness changes reported by UPower when the
firmware or driver handles keyboard backlight keys. Enable **Show keyboard
backlight feedback** in App Settings and keep ROG Control Center running in
the background for feedback with the window closed.

The OSD uses the active Omarchy shell when available, and desktop notifications
on other sessions. Active KDE PowerDevil and GNOME media key services provide
their own feedback. Keyboard backlights that lack a UPower hardware-change signal
continue to rely on desktop key bindings.

## Power profile and Aura feedback

The **Show power profile and Aura feedback** setting shows changes reported by
`asusd`. It supports hardware keys that cycle the kernel power profile directly.
When an Aura key emits an input event for the desktop to handle, bind that key to
`asusctl aura effect --next-mode` to cycle supported effects. An Armoury key may
also be bound to `rog-control-center` to open the existing control window.

## X11 support

X11 is not supported at all, as in I will not help you with X11 issues if there are any due to limited time and it being unmaintained itself. You can however build `rog-control-center` with it enabled `cargo build --features x11`.

### Translations

You can help with translations by following https://slint.dev/releases/1.1.0/docs/slint/src/concepts/translations#translate-the-strings

Begin by copying `rog-control-center/translations/en/rog-control-center.po` to `rog-control-center/translations/<YOUR LOCALE>/rog-control-center.po`, then edit that file.

The binary catalogs are compiled from the `.po` sources at build time, so rebuild to pick up your edits. This needs `msgfmt` from gettext installed.

To test you local translations run `RUST_TRANSLATIONS=1 rog-control-center`.
