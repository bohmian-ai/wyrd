# Review subject

- Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/verdict-response-mapping`.
- Original task: `TASK-001-external-mcp-registration.md`, assigned REQ-011 and REQ-012.
- Approved specification: `SPEC-verification-agent-evidence-context`, revision 6.
- Base: `958d367f31700be3a896d9f12a17770afe77a211`.
- Candidate: `005fe6dde788ddd8364d5f294b5cbba0ee59655a`.
- Range: `git diff 958d367f3...005fe6dde`.
- First review; no prior finding closure.

## Workspace authority

The supplied approved packet is untracked and architecture updates are modified in the workspace. These existing files are authority inputs, not candidate source changes. Unrelated prior packet deletions and completion record are outside this task. Reviewers leave all such work intact. SHA-256 at review start:

| File | SHA-256 |
|---|---|
| Packet `spec.md` | `84da10fd7c1e15fa019a5607cf43635b5b3fef1f32d6cfef7c17146a386d1fc8` |
| Original task | `ab9378062fb9bd1fedd0b2802799e1b0afcbba95b08c2f0a50871e23a4bf61b8` |
| `architecture/wyrd-design.md` | `144af640fa7768e11e55496532aa5d09793446d787433161d16ca01c463a72d4` |
| `architecture/wyrd-security-posture.md` | `e2710a85f114136cd44366dd28e750c5d27012e8ce78b06ddffe98fca4f8ae28` |
| `architecture/bifrost-design.md` | `7c461b7cec9dfffdfe153ae73361bab923bbd1369ac73fa96e1b94cdde428dfa` |

## Navigation and assignments

- `behavior-rev`: requirement coverage, public Card consumers, startup/runtime registry, assertions/execution evidence, owner patterns/rustdoc, mandatory gates and documentation.
- `domain-rev`: outbound authorization, credential selection/storage and tenant isolation, screened destinations/DNS pinning, redirect/cancellation/response policy and relevant SQL capabilities.
- A fresh `ponytail-rev` follows discovery to validate every proposal and coverage independently.

Navigation: `ExternalMcp` in `wyrd-server/src/mcp/external.rs`; `register_mcp_cards` in `boot/mod.rs`; MCP configuration in `config.rs`; `AppState` construction; ordinary Card declaration and unchanged `McpSpec` projections; `ScreenedHttp` and `OperatorKeys`; four `external::pg_tests` journeys in `wyrd-mcp/tests/bifrost/mcp/external.rs`; CLI checked-in fixture assertion. This map is navigation, not a coverage conclusion.

Evidence starts with the original task's commands/RED/GREEN records and the user handoff. These are claims for independent verification, not an intended verdict. The reported authorization-redirect TDD violation remains separate from behavioral acceptance.
