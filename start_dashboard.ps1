# MEV Bot Dashboard - Frontend Dev Server
# Starts the React dashboard with hot reload

Write-Host "🎨 Starting Dashboard Frontend (Dev Mode)..." -ForegroundColor Green
Write-Host ""

# Check if node_modules exists
if (-not (Test-Path "dashboard\node_modules")) {
    Write-Host "📦 Installing npm dependencies..." -ForegroundColor Cyan
    Push-Location dashboard
    npm install
    Pop-Location
    Write-Host "✅ Dependencies installed!" -ForegroundColor Green
    Write-Host ""
}

Write-Host "Configuration:" -ForegroundColor Cyan
Write-Host "  Frontend: http://localhost:5173" -ForegroundColor White
Write-Host "  API Proxy: http://localhost:3001" -ForegroundColor White
Write-Host ""

Write-Host "⚠️  Make sure the bot is running first!" -ForegroundColor Yellow
Write-Host "   Run: .\start_bot.ps1 in another terminal" -ForegroundColor Yellow
Write-Host ""

Push-Location dashboard
npm run dev
Pop-Location
