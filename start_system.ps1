# MEV Bot - Complete System Startup
# Starts both the bot and dashboard in separate windows

Write-Host "Ξ  MEV Bot MEV Bot - Full System Startup" -ForegroundColor Green
Write-Host "============================================" -ForegroundColor Green
Write-Host ""

# Check configuration
if (-not (Test-Path ".env")) {
    Write-Host "❌ No .env file found!" -ForegroundColor Red
    Write-Host "Run .\start_bot.ps1 first to generate it." -ForegroundColor Yellow
    exit 1
}

$envContent = Get-Content ".env" -Raw
if ($envContent -match "CONTRACT_ADDRESS=0xyour_deployed_contract_address_here") {
    Write-Host "❌ CONTRACT_ADDRESS not configured!" -ForegroundColor Red
    exit 1
}

Write-Host "✅ Configuration OK" -ForegroundColor Green
Write-Host ""

# Check if dashboard dependencies are installed
if (-not (Test-Path "dashboard\node_modules")) {
    Write-Host "📦 Installing dashboard dependencies..." -ForegroundColor Cyan
    Push-Location dashboard
    npm install
    Pop-Location
    Write-Host "✅ Dashboard dependencies installed!" -ForegroundColor Green
    Write-Host ""
}

# Start bot in new window
Write-Host "🚀 Starting MEV Bot (backend)..." -ForegroundColor Cyan
Start-Process pwsh -ArgumentList "-NoExit", "-Command", "cd '$PWD'; Write-Host 'Ξ  MEV Bot Backend' -ForegroundColor Green; cargo run --release"

# Wait a bit for bot to start
Write-Host "⏳ Waiting for bot to initialize (10 seconds)..." -ForegroundColor Yellow
Start-Sleep -Seconds 10

# Start dashboard in new window
Write-Host "🎨 Starting Dashboard (frontend)..." -ForegroundColor Cyan
Start-Process pwsh -ArgumentList "-NoExit", "-Command", "cd '$PWD\dashboard'; Write-Host '🎨 Dashboard Frontend' -ForegroundColor Blue; npm run dev"

Write-Host ""
Write-Host "✅ System started!" -ForegroundColor Green
Write-Host ""
Write-Host "Access points:" -ForegroundColor Cyan
Write-Host "  🌐 Dashboard UI:  http://localhost:5173" -ForegroundColor White
Write-Host "  🔌 API:           http://localhost:3001/api/status" -ForegroundColor White
Write-Host "  📡 WebSocket:     ws://localhost:3001/ws/events" -ForegroundColor White
Write-Host ""
Write-Host "Press Ctrl+C in each window to stop" -ForegroundColor Yellow
