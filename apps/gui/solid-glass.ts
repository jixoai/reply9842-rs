//! The one import path for the Solid Glass layer.
//!
//! `apps/gui/vendor/nsh-solid-glass` is pinned by `.gitmodules` at
//! `sg-v1.2.2`; the public layer is `src/sg/**` + `theme/solid-glass.json` +
//! `INTEGRATION.md` (see that document for the consumption contract).
//!
//! The submodule lives **inside** `apps/gui`, not at the repository root: the
//! nsh bundler refuses files outside the app's directory, and the kit's brand
//! mark imports `src/sg/assets/icon.svg`. Importing through this barrel keeps
//! the submodule's own relative imports intact and gives the app one place to
//! change if the pin moves.
export * from "./vendor/nsh-solid-glass/src/sg/index";
