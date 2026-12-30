# Security policy

## Report a problem

Please do not open a public issue for a security problem. Use the contact page on
<https://hyperiondaw.com> and say that it is about Hyperion Engine. Describe the crate, the version
or commit, the system and the steps that show the problem.

## What matters most here

- Memory safety in the crates, above all when they read files, presets or plug-in data from others
- The plug-in scanner and out-of-process hosting

A plug-in is native code from someone else. The scanner and the crash shield protect against
faults, not against a plug-in that is meant to do harm.

## Versions

Fixes go to the newest version on `main` and the newest release.
