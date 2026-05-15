# Security Policy

## Supported Versions

Security fixes are applied to the latest release only while Crate is in early development.

## Reporting a Vulnerability

Please report vulnerabilities privately through GitHub Security Advisories if available, or contact the repository owner directly.

Do not open public issues for secrets, credential exposure, local privilege escalation, or remote code execution reports.

## Local Data

Crate stores settings and imported cookie files in the user's platform-specific application data directory. Cookie files may contain account tokens. Treat them as sensitive credentials.

## Network Exposure

The backend is intended to listen only on loopback addresses. Do not expose the Crate backend to a public network.
