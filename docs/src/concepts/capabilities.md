# Capabilities and Security

## What Are Capabilities?

In Torvyn, a capability is a specific permission to perform an action or access a resource. Capabilities govern what a component is allowed to do beyond pure computation on the data provided through its stream interface.

A Torvyn component that has been granted no capabilities can receive stream elements, read payload data, perform computation, produce output elements, and return results. It cannot read files, read the environment, write to standard output, open network connections, or interact with any other system service. Every additional permission requires an explicit capability grant. (Clocks and random numbers are the current exception: see [What the Sandbox Enforces Today](#what-the-sandbox-enforces-today).)

This model is often called "deny-all by default" or "principle of least privilege." It is the security foundation of Torvyn.

## What the Sandbox Enforces Today

Grants are written per flow node under `[security.grants.<node>]` and become that node's sandbox when `torvyn run` builds the pipeline. `torvyn check` and `torvyn link` validate them the same way, so a grant they accept is a grant `run` enforces as written, and a grant they refuse would fail the run.

| Grant | What the component can do |
|-------|---------------------------|
| *(none)* | Compute on the stream elements it is given. No files, environment, standard output or error, or network. |
| `filesystem:read:<dir>` | Read the directory `<dir>` and everything beneath it. |
| `filesystem:write:<dir>` | Write the directory `<dir>` and everything beneath it. |
| `environment:read` | Read the host's environment variables — all of them. |
| `stdio:stdout`, `stdio:stderr` | Write to the host's standard output or error. |
| `network:tcp-connect[:<scope>]` | Open outbound TCP connections to the addresses in scope. See [Network Scopes](#network-scopes). |
| `network:tcp-listen[:<scope>]` | Bind, and so listen on, the local addresses in scope. |
| `network:udp[:<scope>]` | Send datagrams to the addresses in scope. |

Not yet enforced or provided:

- **Clocks and random numbers** (`clock:wall`, `clock:monotonic`, `random:crypto`, `random:insecure`) are available to every component whether granted or not. The grants are accepted, so a manifest can already state its intent, but they cannot yet be denied.
- **`network:http-outgoing`** is accepted, but `wasi:http` is not provided to components yet, so it grants nothing.
- **Audit records** of individual capability exercises and denials are not produced at runtime yet; the audit types described below exist but are not wired into execution.
- **`default_capability_policy`** has one behaviour: every component receives exactly its grants. `"allow-all"` is accepted by the configuration schema but does not change what a component may do.

## The Deny-All-by-Default Model

The security design is governed by five principles:

**Deny-all by default.** A component with no capability grants can do nothing beyond pure computation on data provided through its stream interface. Every capability must be explicitly granted.

**Fail closed.** If the capability system encounters an ambiguous state — a grant that cannot be resolved, a policy that cannot be evaluated — the default behavior is to deny the operation.

**Static over dynamic.** Catch capability violations at link time (`torvyn link`) rather than at runtime wherever possible. A runtime capability violation is a defect in the static validation pipeline.

**Least privilege.** Operators should grant the minimum capability set needed. Tooling warns when a component requests capabilities that appear excessive for its declared interface type.

**Audit everything.** Every capability exercise, every denial, every grant resolution is recorded as a structured audit event. The audit log is the security team's interface to Torvyn.

## Declaring Capabilities in Component Manifests

> **Design, not yet implemented.** Component-side capability declarations and the link-time comparison with a component's WIT imports described in this section are planned. Torvyn does not read a `[capabilities]` table today; what a component may do is decided by the grants in `[security.grants]` alone.

Components declare their capability requirements in `Torvyn.toml`:

```toml
[component]
name = "my-transform"
version = "0.2.0"

[capabilities.required]
# WASI capabilities this component needs to function
wasi-filesystem-read = true
wasi-clocks = true

[capabilities.optional]
# Capabilities that enhance functionality but are not required
wasi-random = true
# Explicitly declare capabilities not needed (aids auditing)
wasi-network-egress = false

[capabilities.torvyn]
# Torvyn-specific resource requirements
max-buffer-size = "16MiB"
max-memory = "64MiB"
buffer-pool-access = "default"
```

The manifest serves two purposes. First, it informs operators what the component needs, enabling informed trust decisions. Second, it enables bidirectional validation: the host checks that the manifest is consistent with the component's actual WIT imports. If a component's WIT world imports `wasi:filesystem/preopens` but the manifest does not declare `wasi-filesystem-read = true`, this is a link-time error. If the manifest declares `wasi-network-egress = false` but the WIT world imports `wasi:sockets/tcp`, this is also an error. No component can silently gain capabilities it did not declare.

## Capability Taxonomy

Capabilities are organized into domains:

**WASI-aligned capabilities** map to standard WASI interfaces: filesystem read/write (scoped to directory subtrees), TCP connect/listen, UDP, HTTP outgoing, wall clock, monotonic clock, cryptographic random, insecure random, environment variables, stdout, stderr.

**Torvyn-specific capabilities** govern resource and stream access: buffer pool allocation, named pool access, backpressure signal emission, flow metadata inspection, runtime diagnostics query, and custom metrics emission.

Many capabilities require scoping. A filesystem read permission is meaningless without knowing which paths are accessible. A network connect permission can be scoped to specific addresses and port ranges. Scoping rules are directional: a grant with a broader scope satisfies a request with a narrower scope, but never the reverse.

## Network Scopes

A network grant names what it allows after the action:

```text
network:<action>[:<hosts>[:<ports>]]

hosts := "*" | host { "," host }
host  := IPv4 address | "[" IPv6 address "]"
ports := "*" | range { "," range }
range := port | port "-" port          ports 1 to 65535
```

| Grant | Allows |
|-------|--------|
| `network:tcp-connect` | Outbound TCP to any address and port. |
| `network:tcp-connect:*:443` | Outbound TCP to any address, on port 443 only. |
| `network:tcp-connect:192.0.2.10:443` | Outbound TCP to `192.0.2.10:443` and nothing else. |
| `network:tcp-connect:192.0.2.10,192.0.2.11:8000-8099` | Either address, on ports 8000 to 8099. |
| `network:tcp-connect:[2001:db8::10]:443` | An IPv6 address. Brackets are required. |
| `network:tcp-listen:127.0.0.1:8080` | Listening on `127.0.0.1:8080` only — not on every interface, and not on a port the OS chooses. |
| `network:udp:192.0.2.53:53` | Datagrams to `192.0.2.53:53`, sent from an ephemeral local port. |

Each action allows only itself. A grant to connect does not let the component listen, and neither lets it use UDP. Several grants of one action allow the union of their scopes.

**Scopes name addresses, not host names.** The sandbox checks the address a component binds or connects to; it never sees the name the component looked up. A scope such as `api.example.com` or `*.example.com` could only be enforced by guessing which addresses the name meant at the moment of each connection, so such a grant is refused (`E0532`) rather than enforced loosely. Name the addresses, or grant the action without a host scope.

**Name lookups follow the scope.** A component may resolve host names only if one of its grants lets it connect to, or send to, any host. A component scoped to particular addresses cannot resolve names: a lookup is itself a query to a host outside its scope, for an address it could not connect to anyway.

**Malformed scopes are refused.** A scope that does not follow the grammar — a port above 65535, a reversed range, an IPv6 address without brackets — is an error (`E0513`), never a wider grant than the one written.

## Capability Resolution Flow

At link time, `torvyn link` resolves the effective capability set for each component by intersecting what the component requests with what the operator grants:

```mermaid
graph TD
    A["Component Manifest<br/>(required + optional capabilities)"] --> D["Capability Resolver"]
    B["Pipeline Config<br/>(operator grants)"] --> D
    C["WIT World Imports<br/>(actual interface usage)"] --> E["Manifest Validator"]

    A --> E
    E -->|"Mismatch"| F["Link Error:<br/>manifest inconsistent with WIT"]
    E -->|"Consistent"| D

    D --> G{"All required<br/>capabilities granted?"}
    G -->|"No"| H["Link Error:<br/>unmet required capability"]
    G -->|"Yes"| I["Resolved Capability Set"]

    I --> J["Sandbox Configurator"]
    J --> K["Per-Component<br/>Wasm Sandbox Config"]
    J --> L["Audit Log:<br/>grant resolution event"]

    style F fill:#DC2626,stroke:#b91c1c,color:#fff
    style H fill:#DC2626,stroke:#b91c1c,color:#fff
    style I fill:#16A34A,stroke:#15803d,color:#fff
    style K fill:#1E5EF0,stroke:#1a4fd0,color:#fff
    style L fill:#0EA5A0,stroke:#0c918d,color:#fff
```

## Granting Capabilities in Pipeline Configuration

The pipeline operator specifies capability grants in the flow definition:

```toml
[security]
default_capability_policy = "deny-all"

[security.grants.my-transform]
capabilities = [
    "filesystem:read:/data/input",
    "network:tcp-connect:192.0.2.10:443",
]

[security.grants.my-sink]
capabilities = [
    "filesystem:write:/data/output",
    "stdio:stdout",
]
```

Grant keys are flow-node names. Each capability is written `<domain>:<action>[:<scope>]`; `torvyn check` lists the known capabilities when it meets one it does not recognise.

At link time, `torvyn link` computes the intersection of the component's required capabilities and the operator's grants. If any required capability is not granted, linking fails with a clear error message identifying the unmet capability. Optional capabilities that are not granted are silently skipped — the component should handle their absence gracefully.

## Auditing Capabilities in Deployed Pipelines

> **Design, not yet implemented.** The audit records described here are defined, but the runtime does not produce them yet.

Every security-relevant event produces a structured audit record:

- **Capability exercises:** Each time a component uses a granted capability (opens a file, makes a network connection), the exercise is recorded with the component ID, capability identifier, and timestamp.
- **Capability denials:** Each time a component attempts an operation it has not been granted, the denial is recorded. In a properly validated pipeline, runtime denials should never occur (they would have been caught at link time). A runtime denial indicates either a validation gap or a dynamic capability request.
- **Grant resolution events:** The full capability resolution result for each component is logged at pipeline startup, creating a complete audit trail of what each component was authorized to do.

The `torvyn inspect` command can display the capability profile of any component or artifact, showing required capabilities, optional capabilities, and the effective grants in a specific pipeline configuration.

## Security Implications and Best Practices

**Treat capability grants as security policy.** Reviewing a pipeline's `[security.grants]` section should be part of the deployment review process, just as reviewing IAM policies is part of cloud deployment review.

**Use scoped grants.** Grant `filesystem:read:/data/input` rather than `filesystem:read:/`, and `network:tcp-connect:192.0.2.10:443` rather than `network:tcp-connect`. Narrower scopes reduce blast radius.

**Audit capability exercises in production.** Once runtime auditing lands, the `capability.exercises` and `capability.denials` metrics will provide ongoing visibility into what components are actually doing with their granted permissions. Until then, review grants before deployment.

**Verify third-party components before granting capabilities.** Use `torvyn inspect` to examine what capabilities a component requests before adding it to your pipeline. A stateless transform that requests network egress deserves scrutiny.

**Separate concerns across components.** Rather than granting filesystem read and write to a single component, consider splitting into a reader component (read-only filesystem access) and a writer component (write-only access). Each component has a smaller capability surface, and a vulnerability in the reader cannot lead to data modification.
