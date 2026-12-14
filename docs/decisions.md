# omasium · Decision record

[Product plan](plan.md) · [Screen guide](../mockups/index.html)

## Owner decisions

- **Name** — omasium, lowercase. The alternatives in the plan preserve the initial naming exercise. Keep `ob` for now.
- **Direct keys** — the initial mapping followed the Omarchy terminal configurations. The owner ruled out a two-step prefix and clarified Herdr **Desktop**. Its [actual defaults](https://github.com/herdrdev/herdr-app/blob/main/defaults/keys.json) put projects on Alt+digits, tabs on Ctrl+digits, agent navigation on Alt+↑/↓ and the sidebar on Ctrl+Shift+B. Preserve those distinctions. Ctrl+Space stays available to the page and the input method.
- **Navigation** — add a T3-style [recent list](../mockups/switcher.html) and [project picker](../mockups/workspaces.html) with the destination visible before switching. Keep Ctrl+K for mixed search and Ctrl+Shift+P for commands. Ctrl+Tab uses recency, while Ctrl+PageUp/Down follows visible order.
- **Right panel** — a collapsible inspector for the current T3 task, actor, scope and activity. Open it for [watching](../mockups/agent.html), close it for [ordinary work](../mockups/main.html). Leave the conversation with the agent's existing client.
- **Modularity** — evaluate GPUI and design for more than one rendering engine. No engine implementation, scaffolding or packages in this phase.

## Round one · product and architecture

The review prompt covered Qt versus GPUI, engine boundaries, direct access to projects, navigation density, site identity, borrowing a document and the private step. Fable reviewed the brief and the proposed design before the plan was finalized. Its prompt preceded the owner's Herdr Desktop clarification. The second round used the revised requirements.

### Fable 5.2 · xhigh

| Critique | Decision and reason |
| --- | --- |
| Zed's compact lists fit the product. GPUI plus CEF makes the application responsible for too much embedding work. | **Accept.** Reuse the tight rows and predictable focus hierarchy in a Qt Quick design. Chromium composition, input, IME and accessibility matter more than the toolkit's visual defaults. Fable described Linux texture import from memory. [CEF's actual callback contract](https://cef-builds.spotifycdn.com/docs/148.0/classCefRenderHandler.html) allows native planes with limited lifetimes. Keep the GPUI import path an experiment. |
| Remove the engine abstraction. Restrict separation to the product model and views. | **Partly disagree.** Keep a small internal boundary for document identity, revocation, capabilities and lifecycle. Defer interchangeable binary plugins. This preserves the owner's Ladybird and Gecko option without mandating lowest-common-denominator controls. |
| Turn extension and passkey promises into gate tests with named providers and sign-in paths. | **Accept.** Installed packages do not establish parity. Test a blocker, a native-messaging password manager, hardware security keys and phone QR. Keep a working Linux passkey path a daily-use gate. |
| The origin disappears with a hidden rail. Force open the rail during supervision and show a fixed identity indicator. | **Partly accept.** Pin the origin in the expanded rail and retain it along the top when collapsed. Keep ownership and stop controls independent of either panel. A forced-open rail would consume too much of a narrow tile. |
| A timer on copied content promises impossible recall. Send an exact one-shot preview. | **Accept the objection, keep two choices.** “Send once” delivers filtered text. “Lend for 10 min” covers subsequent reads of a changing description within this document. It has a timer and a revoke control. Neither can erase delivered text. |
| Bind accounts to windows so dock changes cannot silently change them. | **Accept.** Display identity and local slot choose where to focus. The project keeps its original profile even when the window moves. This follows the installed Omarchy monitor-workspace mapping. |
| Preserve normal browser keys. Spend a leader on agent actions. Alt+digits could number tabs and Alt+↑/↓ could stay with the page. | **Superseded by owner direction.** Use Herdr Desktop's direct mapping above. Keep Alt+←/→ for web history. Give takeover, sharing and kill their own chords, with confirmation before termination. The guide distinguishes global shortcuts from focused ones. |
| Make watch inert, show machine identity and give waiting a word as well as a symbol. Identify the site, route and resulting account at hand-off. | **Accept.** The third-party page cannot grant access. Notification opens inspection. Verification and resume are separate, with decline available in both. The chip has shape, count and text. |
| Restrict command and agent results to prefixes. Use the existing Agents surface. | **Partly disagree.** Keep the brief's mixed results, with optional `>` and `@` filters and an explicit Enter action per row. The browser chip opens a scoped list that can be hosted within Omarchy Agents. Keep the existing desktop shortcut. |

### Gemini 4 Neon · xhigh

Requested a first-pass architecture critique of Qt Quick versus GPUI with CEF, Servo, WebKitGTK or wry, modular Chromium/Ladybird/Gecko support, profile confinement, lending, memory and keyboard scope. The first attempt found the Antigravity provider disabled. Enabling it at the owner's request allowed T3 to try a session, which failed before the reviewer could answer. Retrying against the written plan returned “Provider is not authenticated.” The local CLI login and T3 provider profile are separate. No recommendation is attributed to Gemini.

## Round two · first complete HTML set

The second requests targeted the ten screens and guide at `1a2f122`. The questions covered the visual hierarchy, Herdr Desktop chords, T3 navigation and inspector, privacy transitions and whether the layouts change the GPUI decision.

