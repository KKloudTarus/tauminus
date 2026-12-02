# End-to-end tests

The specs here drive the real UI in Chromium against the in-memory shell
(`vite --mode e2e`). The Tauri backend has its own Rust tests.

```sh
pnpm e2e                          # every spec
pnpm e2e hosts.spec.ts            # one spec
TAUMINUS_E2E_PORT=1431 pnpm e2e   # a second checkout beside the first
```

## Writing a spec

Import `test` and `expect` from `./fixtures.ts`, not from `@playwright/test`.
The `app` fixture is the window as a set of page objects (`pages/`). A spec
reaches the app through them, so when a screen's markup changes, one file in
`pages/` changes and the specs do not.

```ts
import { expect, test } from "./fixtures.ts";

test.use({ scenario: "ten-hosts" });

test("lists the hosts", async ({ app }) => {
  await app.open();
  await expect(app.hosts.host("dev-box")).toBeVisible();
});
```

| Page           | What it holds                                                            |
| -------------- | ------------------------------------------------------------------------ |
| `app.frame`    | The hosts sidebar, its toggle and sheet, the search button, window sizes |
| `app.terminal` | Tabs, panes, what a pane shows, typing, new tab and split                |
| `app.palette`  | Opening the palette and running a command                                |
| `app.dialogs`  | Dialogs by name, the host key prompt and password sign-in                |
| `app.hosts`    | A saved host's row, a group's header, the host editor, the config import |

Add a selector to a page object the second time two specs need it. A spec
that finds a raw role, test id or class of an old screen in its own file
should move it into the page.

## Scenarios

A scenario is a named starting state, in `scenarios.ts`. Pick one with
`test.use({ scenario })`; the default is `first-launch`. Each one seeds what
the in-memory fakes in `src/ipc` start with and may walk the UI to a state a
seed cannot express. `app.open()` loads the page and runs those steps.

| Scenario             | Starts with                                                                    |
| -------------------- | ------------------------------------------------------------------------------ |
| `first-launch`       | Nothing stored and no saved hosts                                              |
| `this-computer-only` | The dark theme chosen and no saved hosts                                       |
| `ten-hosts`          | The nine hosts of the UI reference's prototype in four groups, two tagged prod |
| `tree-collapsed`     | The same hosts with every group folded                                         |
| `many-panes`         | One tab split into four panes                                                  |

The seed is stored once per browser context, so a reload keeps what the app
saved since. Names and addresses come from the prototype's `src/tau/data.ts`,
so a screenshot sits beside the live prototype. Projects join the seed when
the app reads them from a client.

`scenarios.spec.ts` boots every scenario, checks its `verify` function and
fails on any request that leaves `localhost`. It also fails when a scenario
is missing from the table above.

### Adding a scenario

1. Add an entry to `defined` in `scenarios.ts` with a `description`, a
   `verify` function and whatever it needs of `storage`, `hosts` and `prepare`.
2. Add a row to the table above.
3. If the fakes need a new kind of seed, extend `FakeHostsSeed` (or add the
   client's own) in `src/ipc` and test it there. Only the e2e build loads
   those modules.

## Screenshots

```sh
TAUMINUS_SCREENS=out pnpm e2e screens.spec.ts
```

writes four images per screen listed in `screens.spec.ts`, into `out/`:
`<screen>-desktop-dark.png`, `<screen>-desktop-light.png`,
`<screen>-phone-dark.png` and `<screen>-phone-light.png`. Desktop is
1440 x 900, phone is 390 x 844. They are for review next to the prototype,
not pixel assertions.

## The production bundle

The in-memory shell must never ship. CI builds the app and fails when
`dist/assets` holds the fake shell's text (`command not found`). A scenario's
seed is read only by modules the e2e build imports.
