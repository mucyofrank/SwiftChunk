param([switch]$Kill)

$procs = Get-CimInstance Win32_Process | Where-Object {
    $_.CommandLine -match 'tg-ext-test-|browser_extension_test\.mjs|remote-debugging-port=933'
}

if (-not $procs) {
    Write-Output "no leftover test processes"
    exit 0
}

foreach ($p in $procs) {
    Write-Output ("PID={0} NAME={1} CMD={2}" -f $p.ProcessId, $p.Name, $p.CommandLine)
    if ($Kill) {
        Stop-Process -Id $p.ProcessId -Force -ErrorAction SilentlyContinue
    }
}
