# Security Policy

## Reporting a vulnerability

Please **don't** open a public issue. Use GitHub's private advisory flow:

→ <https://github.com/jahala/tilth/security/advisories/new>

We'll acknowledge within 72 hours and coordinate disclosure with you.

## Supported versions

Only the latest minor release receives security updates. Older versions don't.

## Security testing

Every pull request runs the tests, CodeQL and a build of the fuzz targets. One that touches code a target exercises runs that target too: [fuzz/README.md](./fuzz/README.md) lists them. OpenSSF Scorecard runs on every push to main.
