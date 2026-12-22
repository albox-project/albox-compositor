# Agent guide

## Git commit messages

- Use Conventional Commits: `type(scope): subject`, with `feat`, `fix`,
  `refactor`, `test`, `docs`, `build`, `ci` or `chore` as the type. The subject
  is imperative, lower case and short; the body says what changed and why.
- Never put a task or row id such as `T123` in a commit message (subject or
  body). Those ids belong to one developer's local agentboard; every other
  developer's checkout cannot resolve them. Describe the change in words.

## Known problems

[`docs/problems.md`](docs/problems.md) records the problems we hit and how they
were solved. Search it before you debug.

A change that solves or uncovers a problem updates that file in the same commit,
including its list of open problems. The format is at the top of the file.
