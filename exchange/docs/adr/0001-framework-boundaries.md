# ADR 0001: Framework boundaries

Status: accepted

## Decision

Use Quarkus/Vert.x at the edge, plain Java in the trading core, and Spring
Boot/Modulith in the back office.

## Rationale

The components optimize for different things. Edge services need protocol support,
connection management, and backpressure. The matching engine needs deterministic
single-writer state and predictable allocation. Back-office services need database
transactions, migrations, scheduling, and operational conventions.

Adding Spring, Quarkus, or Hibernate to the matching loop is prohibited by an
architecture test/review rule.
