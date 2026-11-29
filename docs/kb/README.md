# Knowledge base rules

1. Before reading source, search the KB: open `docs/kb/INDEX.md`, or run `powershell -File tools\kb.ps1 <words>`; then open only the matching topic and the exact files/functions it names.
2. After changing behaviour (a default, a timer, a flag, a protocol message, a UI rule), update the relevant topic file in the same change and set its `Last verified:` date.
3. Facts must come from the code (grep the named files), not from memory. If code and KB disagree, the code wins: fix the KB.
4. Keep each topic file <= ~120 lines, bullet style, and `INDEX.md` <= ~120 lines. Add a topic only with an INDEX line.
5. Never write passwords, tokens, key material, key file paths, server credentials or private IPs into the KB.
6. `tools\kb.ps1 -Update` lists the topics with their `Last verified` date and what to re-check.

Header block of every topic: `# Title`, `Keywords:`, `Files:` (exact repo paths + key functions/types), `Last verified:`.
