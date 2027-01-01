# VPC Security Groups

## Software Design Document

Statements about current behavior describe `main` at commit `b9a50984827c28fe0486bd0268066c2d876d3807`.

Requirement: [#7282](https://github.com/dsx-ai-factory/infra-controller/issues/7282), stateful egress rules without destination ports. The same gap drops replies to flows opened by `any` and ICMP permits. [#10950](https://github.com/dsx-ai-factory/infra-controller/issues/10950) covers the rule model: prefix lists, same-tenant references, port ranges and deny semantics.

## Summary

A stateful security group in NICo drops the replies to most of the flows it permits. With `stateful_egress` on, a host whose group permits all egress can't resolve DNS, ping, or open a TCP connection. The rule model is also narrower than what tenants expect from a security group: one prefix and one port range per rule, no references to the tenant's own VPCs, and a deny that also cuts the replies of connections the other direction allowed.

- With `stateful_egress`, every IPv4 permit without a source port tracks connections, in both directions. A reply to a permitted connection passes through the other ACL's established rules, so a tenant writes the flows they want and never the replies. Today only egress TCP and UDP rules with a destination port are tracked, and replies to flows opened by any other permit are dropped. IPv6 keeps today's rule until it is verified on hardware.
- An `any` permit is tracked as TCP, UDP and ICMP, followed by the same rule untracked. Other protocols keep today's behavior and need a rule in each direction.
- Deny rules are never tracked. The established rules sit after every tenant rule in both ACLs.
- The API keeps allow and deny rules with priorities. Core compiles each group into permits only before it reaches the DPU: a deny is subtracted from the lower priority permits it overlaps. A deny then stops new connections without cutting the return path of a connection the other direction allowed, which is how Azure NSGs and Google Cloud firewall rules behave. Port denies that cannot be subtracted within the budget become one untracked deny when every denied port is below 1024, and are refused otherwise.
- Rules gain prefix lists, port lists, and references to the tenant's own VPCs, segments and instances. Core resolves them and counts the result against the rule budget. A write that would push a referencing group past its budget is refused. A port range over every port renders as one rule.
- Every step was checked on a BlueField-3 with HBN 3.4.0: the rendered ACLs for a typical group, both directions, with TCP, UDP and ICMP, under load, across updates.

## 1. Introduction

A network security group (NSG) is a tenant-owned rule set that NICo attaches to a VPC or to an instance. The DPU agent renders it as two NVUE ACLs on the host port: one for traffic leaving the host and one for traffic toward it. Each rule has a direction, an address family, a protocol, one source and one destination prefix, optional port ranges, an action and a priority. Rules are evaluated in priority order and each ACL ends in a deny.

`stateful_egress` on the group, together with the site's `stateful_acls_enabled`, turns on connection tracking. In `main` the agent tracks a rule when it is an egress rule, its protocol is TCP or UDP, it has a destination port and no source port (`crates/agent/src/nvue.rs`, `can_be_stateful`). The IPv4 ingress ACL ends in three established rules, one each for TCP, UDP and ICMP. Ingress rules are never tracked, and the egress ACL has no established rules. IPv6 works the same way on HBN 3.6 and later, with established rules for TCP and UDP.

Two things follow from that:

1. A flow opened through an untracked egress permit gets no conntrack entry, so its replies are dropped by the ingress ACL. The common egress rule "permit any to 0.0.0.0/0" is untracked, so with stateful egress on, the host can't resolve DNS, ping, or open a TCP connection through it. ICMP and portless TCP or UDP rules hit the same problem.
2. Inbound connections work only because their replies match an untracked egress permit. Tracking that egress permit without also tracking the ingress side breaks them: the reply matches the tracked rule's fields but has no conntrack entry, and the DPU doesn't fall through to a later untracked copy.

So tracking has to cover both directions at once.

The rest of the model is narrower than what tenants get from the public clouds. A rule carries one prefix and one port range. The model has a slot for VPC references (`NetworkSecurityGroupRuleNet`), left out on purpose because a referenced VPC could grow past the budget without the group changing, and because a reference to another tenant's VPC hands part of the group to that tenant. A deny is evaluated where it sits and also drops replies it matches.

### 1.1 Purpose

1. Track connections in both directions for every IPv4 permit that can be tracked, and give both ACLs established rules.
2. Keep the API's allow, deny and priority model, and compile each group into permits only before rendering.
3. Add prefix lists, port lists, and same-tenant references, with a budget that holds when a referenced object changes.
4. Count rules the same way in the API and the agent.

The tracking change is a bug fix and ships first. The rest is additive.

### 1.2 Definitions

- **Group.** A network security group.
- **Host ACLs.** The two NVUE ACLs a group renders to: `host_egress`, bound inbound on the host port, and `host_ingress`, bound outbound on it. Directions in a rule are from the instance's side.
- **Tracked rule.** A rendered rule with a conntrack match of `new` and `established`. A packet it permits commits a conntrack entry.
- **Established rules.** Three rules at priorities 65532 to 65534 that permit TCP, UDP and ICMP packets of a tracked connection.
- **Return traffic.** Packets of a connection travelling the opposite way to its first packet.
- **Compile.** Core's step that turns a group's ordered allow and deny rules into an equivalent set of permits.
- **Rule budget.** `max_network_security_group_size`, the most rendered rules a group may produce. Default 200.
- **Reference.** A rule address that names a VPC, a segment or an instance of the group's tenant. Core resolves it to prefixes.

### 1.3 Scope

In scope: IPv4 tracking, compile, port ranges, lists and references, the budget.

Out of scope: changes to IPv6 tracking, which keeps `main`'s rule (open question 1), tracking for `policy_overrides`, which stay stateless and are evaluated first, and flow logs (later work).

## 2. System Architecture

### 2.1 Where Rules Are Evaluated

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 260}}}%%
flowchart TB
    api["Tenant API<br/>allow and deny rules with priorities,<br/>lists and references"] --> compile
    subgraph core["Core"]
        compile["Compile: subtract denies,<br/>resolve references, expand lists and ranges"] --> budget{"Within the<br/>rule budget?"}
    end
    budget -- "no: refused with the count" --> api
    budget -- "yes: resolved version" --> agent["DPU agent"]
    subgraph port["Host port on the DPU"]
        eg["host_egress, bound inbound<br/>site overrides, tenant permits,<br/>established rules, deny"]
        ing["host_ingress, bound outbound<br/>site overrides, tenant permits,<br/>established rules, deny"]
    end
    agent --> eg
    agent --> ing
    h1["Instance"] -- "leaving the host" --> eg
    eg --> v1["VPC routing instance"]
    v2["VPC routing instance"] -- "toward the host" --> ing
    ing --> h2["Instance"]
```

Site overrides are their own ACL, with no final rule, ahead of the group's. The group's two ACLs have the same shape: the tenant's rules, then the three established rules, then a deny. A tracked permit in either ACL commits the connection, and the established rules in the other ACL let its replies through. Packets of a tracked connection that match a tenant permit's fields are permitted there or fall through to the established rules. Untracked permits and denies behave as today.

### 2.2 Running Example

A tenant runs web servers. Their group says:

| Priority | Direction | Rule |
|---|---|---|
| 10 | egress | deny TCP 25 to 0.0.0.0/0 |
| 100 | egress | permit any to 0.0.0.0/0 |
| 100 | ingress | permit TCP 22 from 203.0.113.0/24 |
| 110 | ingress | permit TCP 443 from 0.0.0.0/0 |
| 120 | ingress | permit ICMP from 10.20.0.0/16 |

With this design the DPU renders:

| # | `host_egress` | `host_ingress` |
|---|---|---|
| 1 | deny TCP 25 to 0.0.0.0/0, untracked | permit TCP 22 from 203.0.113.0/24, tracked |
| 2 | permit TCP to 0.0.0.0/0, tracked | permit TCP 443 from 0.0.0.0/0, tracked |
| 3 | permit UDP to 0.0.0.0/0, tracked | permit ICMP from 10.20.0.0/16, tracked |
| 4 | permit ICMP to 0.0.0.0/0, tracked | established TCP, UDP and ICMP |
| 5 | permit `any` to 0.0.0.0/0, untracked | deny |
| 6 | established TCP, UDP and ICMP | |
| 7 | deny | |

The deny of port 25 can't be subtracted from a permit over all ports, and 25 is below 1024, so it stays as one untracked rule ahead of the permits (section 3.3). The group counts 8 rendered rules against the budget of 200; the established rules and the final deny are not counted.

The host can reach anything but SMTP and gets the replies. SSH from the office, HTTPS from anywhere and pings from the VPC reach it, and their replies go back with no egress rule of their own. For a host at 10.20.1.5:

```mermaid
%%{init: {"sequence": {"actorMargin": 24, "width": 120}}}%%
sequenceDiagram
    participant H as Instance<br/>10.20.1.5
    participant E as host_egress
    participant C as Connection<br/>table
    participant I as host_ingress
    participant R as Remote
    H->>E: SYN to port 443<br/>of 198.51.100.7
    E->>C: rule 2 commits
    E->>R: forwarded
    R->>I: SYN-ACK
    I->>C: established<br/>rule matches
    I->>H: delivered
    R->>I: SYN to port 22<br/>from 203.0.113.9
    I->>C: rule 1 commits
    I->>H: delivered
    H->>E: SYN-ACK
    E->>C: entry found
    E->>R: forwarded
    H->>E: SYN to port 25<br/>of 198.51.100.7
    Note over E: rule 1 drops it
```

## 3. Detailed Design

### 3.1 Tracking Both Directions

A rule is tracked when the group and site are stateful and the rule is an IPv4 permit, its protocol is TCP, UDP, ICMP or `any`, and it has no source port. The direction and destination port no longer matter.

- A rule with a source port stays untracked. Tenants write those as manual return rules in stateless groups, and tracking them would commit connections from the reply side.
- A deny is never tracked. It opens no connection.
- IPv6 rules keep `main`'s rule: egress TCP and UDP permits with a destination port, on HBN 3.6 and later.

Both ACLs end with the established rules, after every tenant rule, so a tenant deny is evaluated before them.

The established rules cover TCP, UDP and ICMP. An `any` permit is therefore rendered as four rules in a row: TCP, UDP and ICMP tracked, then the original rule untracked. TCP, UDP and ICMP get tracking. Every other protocol matches the untracked rule exactly as it does today, so GRE or ESP between two hosts that permit `any` both ways keeps working.

The agent change is in `can_be_stateful`, in rule preparation, which splits tracked `any` permits, and in the FNN and ETV templates, which track IPv4 ingress permits, give the IPv4 egress ACL established rules, and check the action before adding a conntrack match, as the IPv6 rule already does.

### 3.2 Port Ranges

NICo already expands a port range into one rule per port before rendering. That stays, with one change: a range over every port, 0-65535 or 1-65535, renders as one rule with no port match. In `main` that range counts as 65,535 rules or more and is always refused.

On HBN 3.4.0 a tracked rule with a port range matched only the first port of the range, in both directions, so a tracked range rule can't be rendered as one rule. Any other range therefore expands, and a range whose expansion would take the group past its budget is refused at write time with the count it needs. At the default budget that includes 30000-32767. Rendering a range as one tracked rule is open question 4.

### 3.3 Deny Rules

Today a deny drops every packet it matches where it sits. With tracking in both directions that includes return traffic: an ingress deny from 10.1.0.0/16 also drops replies to connections the host opened toward 10.1.0.0/16. Azure NSGs and Google Cloud firewall rules apply a deny to new connections only. AWS security groups have no denies.

Core compiles each group before it is sent to the DPU:

1. Walk the rules of one direction and family in priority order.
2. For each permit, subtract every deny with a lower priority number that overlaps it. A permit at a lower priority number than a deny keeps its traffic.
3. Drop the denies. What remains is a union of permits, so their order no longer matters.

Subtraction works per field:

- **Address.** The permit's prefix minus the deny's prefix, as the smallest set of prefixes that covers the difference. One IPv4 subtraction yields at most 32 prefixes.
- **Protocol.** A deny of one protocol removes it from an overlapping `any` permit: the `any` permit becomes the other protocols it can name.
- **Port.** When the permit lists ports, the denied ports are removed from the list. When the permit matches all ports, the difference can't be expanded within the budget. If every denied port is below 1024, Core keeps the deny as one untracked rule ahead of the permit: replies travel to the client's ephemeral port, which is above 1024, so the deny can't match return traffic. Otherwise the write is refused, with the count it would have needed.

In the running example, an added ingress rule "deny any from 203.0.113.128/25" at priority 50 compiles the SSH permit down to 203.0.113.0/25 and the HTTPS permit into the 25 prefixes that cover 0.0.0.0/0 without 203.0.113.128/25, and then disappears. The group grows from 8 to 32 rendered rules. New connections from the upper half are refused, and replies to the host's own connections toward 203.0.113.200 still arrive through the established rules.

The rendered result has only tracked permits, untracked permits for protocols that can't be tracked, untracked low-port denies, the established rules and the final deny. A site SMTP block is the common case of a low-port deny.

Compile runs in Core on create and update, so a refused group is refused at the API with a reason. The stored group keeps the tenant's rules as written.

### 3.4 Lists and References

A rule's source and destination each take a list of prefixes or references, and its ports take a list of ports and ranges. Core expands lists the same way it expands ranges today.

A reference names a VPC, a segment or an instance. Core resolves a VPC to its prefixes, a segment to its prefix, and an instance to its interface addresses. This answers the two reasons references were left out:

- **Ownership.** A reference must name an object of the group's own tenant. A tenant can't reach into another tenant's addresses, and nobody else's change can widen a tenant's group.
- **Budget.** Core resolves references when the group is written and counts the result. A later write that would grow a referenced object, such as adding a prefix to a VPC, is refused if a group that references it would pass its budget, and the error names the group. Nothing silently overflows on the DPU.

When a referenced object changes within the budget, Core bumps the group's resolved version, and the DPUs pick it up through the existing propagation status.

References to other groups, AWS's "source security group", are later work. They make sense once an instance can carry more than one group.

### 3.5 Defaults and Attachment

A group with no rules denies both directions, as today. Attachment stays as it is: a group on a VPC applies to its instances, and a group on an instance replaces the VPC's. There is no intersection of a subnet group and an interface group as in Azure. A consumer that wants a default rule set for new VPCs creates and attaches a group itself.

### 3.6 Rule Budget

The budget counts rendered rules: after compile, after splitting tracked `any` permits into four, after list, reference and range expansion. The API and the agent use one shared function, so the API refuses what the agent would refuse. In `main` the API counts port-range products and the agent counts prefix and port products, and neither counts the `any` split.

The established rules and the final deny are not counted.

### 3.7 Updates

Every write to a group, and every change to an object a group references, takes the same path to the DPUs:

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 260}}}%%
flowchart TB
    w["Group created or updated"] --> c["Compile, resolve references,<br/>expand lists and ranges"]
    r["Referenced VPC, segment or<br/>instance changes"] --> c2["Re-resolve every group<br/>that references it"]
    c --> b{"Within the<br/>rule budget?"}
    c2 --> b
    b -- "no" --> refuse["The write is refused,<br/>naming the group and the count"]
    b -- "yes" --> v["Group stored,<br/>resolved version bumped"]
    v --> a["Each DPU's agent fetches the version<br/>and renders both ACLs"]
    a --> st["Propagation status shows<br/>which DPUs applied it"]
```

An update re-renders both ACLs. Connections that unrelated rules carry survive it: on hardware, a persistent TCP session in each direction kept running across rule changes. A change that removes the permit a connection matched stops new packets of that connection that match no other permit.

### 3.8 Validation on Hardware

All on one BlueField-3 with HBN 3.4.0, on the host port of a tenant instance, with an automatic revert after 90 seconds.

- The rendered shape (tracked TCP, UDP and ICMP permits, established rules last, final deny, both directions) passed TCP, UDP and ICMP in both directions. A 1 GB/s TCP fetch stayed in hardware, and a 50,000-packet UDP flood arrived with no loss.
- Tracked permits with CIDR prefixes matched only their prefixes.
- A tracked rule with a port range matched only its first port. Single ports matched.
- An untracked deny ahead of tracked permits, with the established rules last, held. It also dropped replies it matched, which is why denies are compiled.
- Tracking only the egress side broke new inbound connections, including with an untracked copy of the rule after the tracked one.
- The ACLs this design renders for a group like the running example (an untracked deny, `any` split into tracked TCP, UDP and ICMP plus an untracked copy, tracked ingress permits, established rules on both ACLs) passed in both directions. Outbound TCP, DNS and ping got their replies and the denied port stayed closed. Inbound SSH, a 1 GB/s HTTP fetch, UDP echo and ping all worked. The same group as `main` renders it dropped the replies to outbound TCP and DNS.
- With that render loaded, a TCP and a UDP listener on ports with no ingress permit stayed unreachable, and both answered before and after. Tracking a rule without ports does not admit new inbound connections.

### 3.9 Compatibility and Migration

For groups with `stateful_egress` off nothing changes.

For stateful groups, three things change, all toward what tenants expect from a stateful group:

1. Flows opened by `any`, ICMP and portless permits get their replies. Today they are dropped.
2. Replies to permitted inbound connections pass without an egress rule. Groups that already have one keep working.
3. With compile, a deny stops only new connections. A group that relied on a deny to cut replies of connections opened from the other side needs to narrow the opposite permit instead.

`stateful_egress` keeps its name. Renaming it is open question 3.

### 3.10 Implementation Milestones

1. Agent: track permits both ways, split `any`, established rules on both ACLs, deny never tracked. Manual updated.
2. One budget function shared by the API and the agent, counting the `any` split.
3. Compile in Core, with refusal reasons on create and update.
4. Prefix lists, port lists and same-tenant references, with the growth check on referenced objects.
5. The same change for IPv6, after it is verified on hardware.

## 4. Technical Considerations

### 4.1 Security

A deny is never tracked and the established rules come after every tenant rule, so whatever a tenant denies is evaluated before any established rule. References are limited to the tenant's own objects. Site overrides stay stateless and come first, so a tenant can't open a path the site closed.

### 4.2 Scale

Compile multiplies rules. One address subtraction is at most 32 prefixes per permit and deny pair, and the budget refuses anything that grows past the limit at write time. The `any` split adds three rules per tracked `any` permit.

Every tracked connection holds an entry in the DPU's connection table, so the table bounds how many tracked connections the instance behind the DPU can have open at once. Tracking in both directions and tracking `any` permits put more of a host's connections in that table than `main` does.

### 4.3 Observability

Refusals carry the rendered count and the rule that caused it. Flow logs are later work.

## 5. Alternatives Considered

- **Track egress only, as today but for all permits.** Breaks inbound connections, as section 1 explains.
- **Track `any` as one protocol-less rule.** Commits TCP, UDP and ICMP, but the established rules only cover those three, so replies of other protocols would be dropped where today they pass.
- **Keep denies on the DPU in priority order.** Simple, and correct for new connections, but a deny also drops return traffic it matches. That is AWS network ACL behavior, and tenants writing a security group expect Azure or Google Cloud behavior.
- **Azure-style subnet and interface groups evaluated together.** NICo's instance group replaces the VPC group, which is simpler to reason about. Several groups per instance can come later as a union.

## 6. Relationship to Other Work

Public IPs and NAT gateways (the VPC public IP design, #10321) translate on the DPU. A group sees the instance's private address on the host port, so rules are written against private addresses whatever the instance's public address is.

## 7. Open Questions

1. IPv6: track ingress permits, ICMPv6 and `any`, and give the IPv6 egress ACL established rules, once verified on hardware with HBN 3.6 or later.
2. Should protocols beyond TCP, UDP and ICMP be tracked if HBN gains established matching for them?
3. Rename `stateful_egress` to `stateful`, with the old name accepted as an alias.
4. Render a port range as one tracked rule once HBN matches every port of the range in a tracked rule. Until then a large range needs a larger budget.

## 8. Later Work

- References to other groups.
- Several groups per instance, as a union.
- Flow logs per group.
