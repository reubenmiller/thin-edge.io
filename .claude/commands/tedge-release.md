---
name: tedge-release
description: Roll out a thin-edge.io release (optionally trigger it), update the community projects, run community-testing, tracked in a GitHub issue
argument-hint: "[--release patch|minor|major] [--version X.Y.Z] [--only a,b] [--skip a,b] [--issue N]"
---

Perform the release rollout defined here:

@.agents/skills/tedge-release/SKILL.md

The list of community projects and how to update each one is in @.agents/skills/tedge-release/projects.md

Arguments: $ARGUMENTS

If no arguments are given, ask whether the thin-edge.io release itself still needs to be triggered, then continue as described in the process.
