# MEV Bot Dashboard - Startup Script
# Starts the bot with dashboard enabled

Write-Host "Ξ  Starting MEV Bot MEV Bot with Dashboard..." -ForegroundColor Green
Write-Host ""

# Check if .env exists
if (-not (Test-Path ".env")) {
    Write-Host "⚠️  No .env file found. Copying from .env.example..." -ForegroundColor Yellow
    Copy-Item ".env.example" ".env"
    Write-Host "✅ Created .env file. Please edit it with your credentials before running!" -ForegroundColor Red
    Write-Host ""
    Write-Host "Required configuration:" -ForegroundColor Yellow
    Write-Host "  - PRIVATE_KEY (your wallet private key)" -ForegroundColor Yellow
    Write-Host "  - BUNDLE_SIGNER_KEY (separate key for Flashbots)" -ForegroundColor Yellow
    Write-Host "  - CONTRACT_ADDRESS (deployed MEV contract)" -ForegroundColor Yellow
    Write-Host "  - NETHERMIND_HTTP and NETHERMIND_WS (RPC endpoints)" -ForegroundColor Yellow
    Write-Host ""
    exit 1
}

# Check if contract address is set
$envContent = Get-Content ".env" -Raw
if ($envContent -match "CONTRACT_ADDRESS=0xyour_deployed_contract_address_here") {
    Write-Host "⚠️  CONTRACT_ADDRESS not configured in .env!" -ForegroundColor Red
    Write-Host "Please edit .env and set your deployed contract address." -ForegroundColor Yellow
    exit 1
}

Write-Host "Configuration:" -ForegroundColor Cyan
Write-Host "  Dashboard: http://localhost:3001" -ForegroundColor White
Write-Host "  WebSocket: ws://localhost:3001/ws/events" -ForegroundColor White
Write-Host ""

Write-Host "Starting bot..." -ForegroundColor Cyan
cargo run --release --bin rust-ethereum-mev-bot

Write-Host ""
Write-Host "Bot stopped." -ForegroundColor Yellow
