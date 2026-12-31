The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/).

The sections should follow the order `Added`, `Changed`, `Deprecated`,
`Removed`, and `Fixed`.

Platform specific changed should be added to the end of the section and grouped
by platform name. Common API additions should have `, implemented` at the end
for platforms where the API was initially implemented. See the following example
on how to add them:

```md
### Added

- Add `Window::turbo()`, implemented on X11, Wayland, and Web.
- On X11, add `Window::some_rare_api`.
- On X11, add `Window::even_more_rare_api`.
- On Wayland, add `Window::common_api`.
- On Windows, add `Window::some_rare_api`.
```

When the change requires non-trivial amount of work for users to comply
with it, the migration guide should be added below the entry, like:

```md
- Deprecate `Window` creation outside of `EventLoop::run`

  This was done to simply migration in the future. Consider the
  following code:

  // Code snippet.

  To migrate it we should do X, Y, and then Z, for example:

  // Code snippet.

```

The migration guide could reference other migration examples in the current
changelog entry.

### Changed

- Bump MSRV from `1.86` to `1.88`.

## Unreleased

### Added

- On Wayland, add `WindowExtWayland::set_content_margin`, `WindowExtWayland::tiled_edges` and `WindowExtWayland::set_input_region`.
- On Wayland, add `WindowAttributesWayland::with_client_side_decorations`.

### Changed

- On Windows, scrolling with a precision touchpad now sends `MouseScrollDelta::PixelDelta`, with a
  `TouchPhase` that tells when it starts and ends, and `ScrollSource::Finger`.

### Fixed

- On Wayland, fix setting the clipboard and the primary selection failing when the only input so far was touch.
