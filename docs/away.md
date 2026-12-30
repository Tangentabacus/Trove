# Away from home

How a computer reaches the server from any other network, such as a café or an office, without opening a port on the router and without a server on the internet. The reasons are in [D39](decisions.md#d39-a-tailscale-of-its-own).

## 1. For the people who use it

1. **On the server**: Settings, **Away from home**, **Turn on**, then sign in to [Tailscale](https://tailscale.com). It is free for personal use.
2. **On each computer**: Trove offers **Set up**. Sign in with the same account.

Nothing else has to be installed or configured, neither on the server nor on the computer. From then on Trove switches between the two ways by itself. Both sides are off until somebody turns them on.

A phone or computer that already runs Tailscale with that account can open the address on the settings page in a browser.

## 2. Parts

`trove-away` ([away/](../away/main.go)) is a small Go program around Tailscale's own library, `tsnet`. `trove-server` and `trove-engine` each start one as a child process. It makes the server or the computer a machine of its own in the user's private network, inside the process: no driver, no administrator, no change to the system's network, and no conflict with a Tailscale that is already installed.

It only passes bytes along:

| Side | It |
|---|---|
| Server | Listens inside the private network, on the server's port and on 443, and hands each connection to a local port of the server with the caller's address in front. So the log shows which machine called |
| Computer | Listens on a local port, and connects the engine to the one address it asks for. It accepts nothing from the network |

Both local ports want a secret that is new at each start, so other programs on the machine cannot use them.

The parent talks to it in lines of JSON over standard input and output, and it ends when its input ends. If it stops, the parent starts it again. If it is missing or broken, everything on the home network works as before.

## 3. What protects the files

- **Trove's own TLS runs from end to end inside Tailscale's encryption**, with the same pinned certificate and the same keys as at home ([keys.md §7](keys.md#7-tls-and-trust)). Being in the private network gives nobody access to a file.
- **Nothing is open to the internet.** Only machines that the Tailscale account lets in can reach the server at all.
- **Tailscale learns** the account, the names and addresses of the machines, and when they are connected. If two machines cannot reach each other directly, its relays pass on data that they cannot read. Trove turns off the log that the library would send to Tailscale.
- **Whoever signs the server in takes it into their network.** So only an admin sees the sign-in link, and turning it on or off is logged as `config.updated`. Users see only the address, in `get_self`.
- The machine's own key is in `away/` in the data directory of the server and of the app, readable like the rest of it. Turning it off signs out and deletes it.

## 4. Which way a computer takes

The engine learns the address from `get_self` and keeps it, so it knows it when it needs it.

- The home address comes first. When it does not answer, or something else answers there, the engine tries the other one.
- While it uses the way through Tailscale, it looks every 15 seconds whether home is back, and then returns to it.
- It checks the way from time to time while at home, so that the window can say that it works before anybody leaves.
- It can be set up from afar too: the problem "Your server cannot be reached" offers it, if the server had it turned on when the computer last reached it.

## 5. Signing in again

Tailscale ends a sign-in after 180 days by default. The server's page says so two weeks before, and the app one week before, each with a button that renews it. **Disable key expiry** in the menu of a machine, in [Tailscale's list of machines](https://login.tailscale.com/admin/machines), turns this off.

Other people on the same server need access to the private network as well. Invite them to the account's network, or share the server's machine with them, both on Tailscale's page.

## 6. Settings and limits

| Environment variable | For |
|---|---|
| `TROVE_AWAY_CONTROL` | The address of another coordination server, such as Headscale. It has to be set on both sides |
| `TROVE_AWAY_PROGRAM` | Where `trove-away` is, if it is not next to the program that starts it |
| `TROVE_AWAY_LOG` | Any value: writes the library's log to standard error |

- A server with `TROVE_PLAIN_HTTP` cannot turn it on, because its proxy decides how it is reached.
- A server without Docker needs the file `trove-away` from the same release next to `trove-server`.
- It needs about 50 MB of memory on each side while it is on, and none while it is off.
- Folders for everyone on a shared computer ([client.md §3](client.md#3-shared-computers)) sync only on the server's own network.
- One address for everybody without Tailscale (its Funnel) is not offered. That would put the sign-in page on the public internet, which needs a security review first.

## 7. Tests

`away/testnet` stands in for Tailscale's service, with its own code for tests: it lets machines in and relays between them, all on one computer. With it, [away.rs](../crates/client/tests/away.rs) turns everything on, takes a laptop away from home and back, and turns it off again. `browser.cjs` walks through the server's page, and `test.ps1` does it with the installed app on Windows. The tests need Go to build both programs; without `TROVE_AWAY_PROGRAM` and `TROVE_AWAY_TESTNET`, `cargo test` leaves this one out.

Not covered by them: Tailscale's real service, and direct connections through real routers.
