function Clear-TestHostEnvironment([hashtable]$Previous) {
    foreach ($key in @("AGYRS_HOST_PROFILE", "AGYRS_OUTPUT_PROFILE", "AGYRS_OUTPUT_DEDUP", "AGYRS_READ_EXPAND", "AGYRS_CODEX_PATCH_RECEIPT",
            "AGYRS_MAX_INLINE_BYTES", "AGYRS_SHELL_DEFAULT_PREVIEW_BYTES", "AGYRS_SESSION_ID", "CODEX_THREAD_ID")) {
        $Previous[$key] = [Environment]::GetEnvironmentVariable($key)
        Remove-Item -LiteralPath "Env:$key" -ErrorAction SilentlyContinue
    }
}

function Get-RustTestNotes([string]$Text, [ValidateSet('', 'nextest', 'test')][string]$Runner) {
    if ($Runner -ne 'test') {
        $nextest = [regex]::Matches($Text, 'Summary \[[^\]]+\]\s+(\d+)\s+tests? run:\s+(\d+)\s+passed(?:\s*\([^)\r\n]*\))?(?:,\s*(?:[^,\r\n]*,\s*)*(\d+)\s+skipped)?')
        foreach ($match in $nextest) {
            $run = [int]$match.Groups[1].Value
            $passed = [int]$match.Groups[2].Value
            $skipped = [int]$match.Groups[3].Value
            if ($run -eq 0 -or $passed -eq 0) {
                throw "executed 0 passing nextest tests (run=$run, passed=$passed, skipped=$skipped)"
            }
            if ($skipped -gt 0) { "$skipped skipped" }
        }
        if ($nextest.Count -gt 0) { return }
        # --success-output final includes per-test libtest summaries even without a run summary.
        if ($Runner -eq 'nextest') { throw 'is missing Rust test summary output (nextest)' }
    }

    # Cargo emits one summary per test target, including empty doctest suites.
    $cargo = [regex]::Matches($Text, 'test result:\s+(?:ok|FAILED)\.\s+(\d+)\s+passed;\s+(\d+)\s+failed;\s+(\d+)\s+ignored;')
    if ($cargo.Count -eq 0) {
        if ($Runner -eq 'test') { throw 'is missing Rust test summary output (cargo test)' }
        return
    }
    $totalPassed = 0
    $totalIgnored = 0
    foreach ($match in $cargo) {
        $totalPassed += [int]$match.Groups[1].Value
        $totalIgnored += [int]$match.Groups[3].Value
    }
    if ($totalPassed -eq 0) { throw "executed 0 passing cargo tests (ignored=$totalIgnored)" }
    if ($totalIgnored -gt 0) { "$totalIgnored ignored" }
}
