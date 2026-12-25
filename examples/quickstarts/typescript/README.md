# Wyrd quickstarts in TypeScript

Three independent guides: verification, Bifrost, and OpenTelemetry. Use a
development workspace where you can write data. No model key is needed.

You need Node 22.18 or later and pnpm.

## Install and sign in

Run every command from this directory, in the same terminal. `wyrd auth login`
opens your browser and saves the login for the programs to use.

`WYRD_CONFIG_HOME` gives these guides their own settings directory. A server or
workspace saved in your usual Wyrd settings would override the two below it.

```sh
export WYRD_CONFIG_HOME="$HOME/.wyrd-starter"
export WYRD_SERVER_URL=https://wyrd.example.com
export WYRD_TENANT=northstar
pnpm install
pnpm wyrd auth login
```

## YAML verification

`support-reply.yaml` declares a Service and attaches the Verifier in
`no-refund-promise.yaml`. `verify.ts` declares both and checks one reply.

```sh
node verify.ts
```

It prints `failed` and the ID of the retained result. Change the reply to
`I'll check your request.` and run it again for `passed`. Open either result in
the console under Verify.

## Native verification

`native.ts` builds the same check with the TypeScript SDK, under its own names.

```sh
node native.ts
```

It prints `failed` and the ID of the retained result. Change the reply to
`I'll check your request.` and run it again for `passed`.

## Bifrost

`table.ts` registers `demo_tickets`, writes one new ticket, and reads that
ticket back. Registering the same columns again changes nothing. Each run adds
a row.

```sh
node table.ts
```

## OpenTelemetry

`telemetry.ts` declares the `hello-wyrd` Service and exports one `hello` span.

```sh
export WYRD_DEPLOYMENT_ENVIRONMENT=development
node telemetry.ts
```

The greeting alone does not confirm delivery. Find `hello` under `hello-wyrd` in
the console at Observe → Traces.
