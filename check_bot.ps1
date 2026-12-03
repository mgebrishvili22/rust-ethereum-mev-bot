Start-Sleep -Seconds 60
$p = Get-Process -Id $args[0] -ErrorAction SilentlyContinue
if ($p) { "ALIVE" } else { "DEAD" }
"STDERR:"
Get-Content "$PSScriptRoot\bot_run34_stderr.log" -Tail 30
"STDOUT:"
Get-Content "$PSScriptRoot\bot_run34_stdout.log" -Tail 10
