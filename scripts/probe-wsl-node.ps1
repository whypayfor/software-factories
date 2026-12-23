<#
.SYNOPSIS
Checks whether this Windows PC can run Firecracker microVMs inside WSL 2.

.DESCRIPTION
Run it in a normal PowerShell window, without administrator rights:

    powershell -NoProfile -ExecutionPolicy Bypass -File .\probe-wsl-node.ps1

It reads Windows settings, starts your default WSL 2 distribution, and reads
kernel settings there as the Linux root user. If /dev/kvm is missing it loads
the stock KVM module, which WSL forgets when it next stops. It installs
nothing, writes no file, starts no virtual machine other than WSL itself and
sends nothing anywhere.

The output contains no user name, host name, distribution name or path.

.PARAMETER TimeoutSeconds
How long to wait for WSL to answer.
#>
[CmdletBinding()]
param(
    [ValidateRange(10, 600)]
    [int]$TimeoutSeconds = 120
)

Set-StrictMode -Version 2.0
$ErrorActionPreference = 'Stop'

$LinuxProbe = @'
set -u
say() { printf '%s=%s\n' "$1" "$2"; }

release=$(uname -r)
say kernel "${release%%-*}"
case "$release" in
  *-microsoft-standard-WSL2) say stock_kernel yes ;;
  *) say stock_kernel no ;;
esac
say arch "$(uname -m)"

flags=$(grep -m1 -E '^flags' /proc/cpuinfo || true)
module=
case " $flags " in
  *" vmx "*) module=kvm_intel; say cpu_virtualization "vmx (Intel)" ;;
  *" svm "*) module=kvm_amd; say cpu_virtualization "svm (AMD)" ;;
  *) say cpu_virtualization missing ;;
esac

if [ -c /dev/kvm ]; then
  say kvm_module "already loaded"
elif [ -z "$module" ]; then
  say kvm_module "not tried"
elif ! command -v modprobe >/dev/null 2>&1; then
  say kvm_module "no modprobe in this distribution"
elif modprobe "$module" >/dev/null 2>&1 </dev/null; then
  say kvm_module "loaded by this probe"
else
  say kvm_module "failed to load"
fi

if [ ! -c /dev/kvm ]; then
  say dev_kvm missing
elif ( : <>/dev/kvm ) 2>/dev/null; then
  say dev_kvm "present, opens read-write"
else
  say dev_kvm "present, does not open"
fi

if [ ! -c /dev/kvm ]; then
  say kvm_api "not checked"
elif command -v perl >/dev/null 2>&1; then
  perl - <<'PERL' 2>/dev/null || say kvm_api "check failed"
open(my $kvm, "+<", "/dev/kvm") or die;
sub query { my $r = ioctl($kvm, $_[0], 0 + $_[1]); return defined $r ? $r + 0 : -1; }
my %caps = (IRQCHIP => 0, USER_MEMORY => 3, SET_TSS_ADDR => 4, EXT_CPUID => 7,
  MP_STATE => 14, IRQFD => 32, PIT2 => 33, PIT_STATE2 => 35, IOEVENTFD => 36,
  ADJUST_CLOCK => 39, VCPU_EVENTS => 41, DEBUGREGS => 50, XSAVE => 55, XCRS => 56);
my @missing = grep { query(0xAE03, $caps{$_}) <= 0 } sort keys %caps;
print "kvm_api=", query(0xAE00, 0), "\n";
print "kvm_missing=", (@missing ? join(" ", @missing) : "none"), "\n";
print "kvm_realtime_clock=", ((query(0xAE03, 39) & 4) ? "yes" : "no"), "\n";
PERL
else
  say kvm_api "not checked, no perl in this distribution"
fi

config=
if [ -r /proc/config.gz ]; then
  config=$(gzip -dc /proc/config.gz 2>/dev/null || true)
fi
for option in KVM KVM_INTEL KVM_AMD SECCOMP_FILTER EPOLL EVENTFD TIMERFD EXT4_FS VSOCKETS VHOST_VSOCK; do
  value=$(printf '%s\n' "$config" | grep -E "^CONFIG_$option=" | cut -d= -f2)
  if [ -z "$config" ]; then value=unknown; elif [ -z "$value" ]; then value=no; fi
  say "config_$option" "$value"
done
if [ -c /dev/vsock ]; then say dev_vsock present; else say dev_vsock missing; fi

nested=$(cat "/sys/module/${module:-none}/parameters/nested" 2>/dev/null || echo unknown)
say kvm_nested "$nested"
hyperv=$(dmesg 2>/dev/null | grep -m1 -oE 'Nested features: 0x[0-9a-f]+' | cut -d' ' -f3)
say hyperv_nested_features "${hyperv:-unknown}"
say clocksource "$(cat /sys/devices/system/clocksource/clocksource0/current_clocksource 2>/dev/null || echo unknown)"
say vcpus "$(grep -c ^processor /proc/cpuinfo)"
say memory_mib "$(awk '/^MemTotal:/ {print int($2 / 1024)}' /proc/meminfo)"
if grep -qE '^[0-9a-f]+ [0-9a-f]+ [0-9a-f]+ 00 ' /proc/net/if_inet6 2>/dev/null; then
  say global_ipv6 yes
else
  say global_ipv6 no
fi
say done yes
'@

function Show-Fact([string]$Name, $Value) {
    if ($null -eq $Value -or "$Value" -eq '') { $Value = 'unknown' }
    '{0,-34} {1}' -f $Name, $Value
}

function Read-Registry([string]$Path, [string]$Name) {
    try { (Get-ItemProperty -Path $Path -Name $Name -ErrorAction Stop).$Name } catch { $null }
}

function Read-Cim([string]$Class, [string]$Namespace = 'root\cimv2') {
    try { Get-CimInstance -ClassName $Class -Namespace $Namespace -ErrorAction Stop | Select-Object -First 1 } catch { $null }
}

function Read-Property($Object, [string]$Name) {
    if ($null -eq $Object) { return $null }
    $property = $Object.PSObject.Properties[$Name]
    if ($null -eq $property) { return $null }
    $property.Value
}

function Invoke-Wsl([string]$Program, [string]$Arguments) {
    $info = New-Object System.Diagnostics.ProcessStartInfo
    $info.FileName = $Program
    $info.Arguments = $Arguments
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.RedirectStandardInput = $true
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $info.StandardOutputEncoding = [System.Text.Encoding]::UTF8
    $info.EnvironmentVariables['WSL_UTF8'] = '1'
    $process = [System.Diagnostics.Process]::Start($info)
    $process.StandardInput.Close()
    $output = $process.StandardOutput.ReadToEndAsync()
    $errors = $process.StandardError.ReadToEndAsync()
    if (-not $process.WaitForExit($TimeoutSeconds * 1000)) {
        try { $process.Kill() } catch { }
        return @{ TimedOut = $true; ExitCode = -1; Output = '' }
    }
    [void]$errors.Result
    @{ TimedOut = $false; ExitCode = $process.ExitCode; Output = $output.Result }
}

$problems = New-Object System.Collections.Generic.List[string]
$notes = New-Object System.Collections.Generic.List[string]

'== Windows =='
$os = Read-Cim 'Win32_OperatingSystem'
$system = Read-Cim 'Win32_ComputerSystem'
$cpu = Read-Cim 'Win32_Processor'
$guard = Read-Cim 'Win32_DeviceGuard' 'root\Microsoft\Windows\DeviceGuard'
$currentVersion = 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion'
$build = [int](Read-Registry $currentVersion 'CurrentBuildNumber')
$revision = [int](Read-Registry $currentVersion 'UBR')
$cpuName = "$(Read-Property $cpu 'Name')".Trim()
$cpuVendor = "$(Read-Property $cpu 'Manufacturer')"
$ram = Read-Property $system 'TotalPhysicalMemory'
$model = "$(Read-Property $system 'Model')"
$portable = (Read-Property $system 'PCSystemType') -eq 2
$insideVm = $model -match 'Virtual|VMware|KVM|QEMU|Standard PC'

Show-Fact 'Edition' (Read-Property $os 'Caption')
Show-Fact 'Build' "$build.$revision"
Show-Fact 'CPU' $cpuName
Show-Fact 'Cores / threads' "$(Read-Property $cpu 'NumberOfCores') / $(Read-Property $cpu 'NumberOfLogicalProcessors')"
if ($null -ne $ram) { Show-Fact 'RAM (GiB)' ([math]::Round($ram / 1GB, 1)) }
Show-Fact 'Laptop' $portable
Show-Fact 'Windows is itself a VM' $insideVm
Show-Fact 'Hypervisor running' (Read-Property $system 'HypervisorPresent')
Show-Fact 'Virtualization-based security' $(switch (Read-Property $guard 'VirtualizationBasedSecurityStatus') { 0 { 'off' } 1 { 'enabled, not running' } 2 { 'running' } default { 'unknown' } })
$services = @(Read-Property $guard 'SecurityServicesRunning')
Show-Fact 'Memory integrity running' $(if ($null -eq $guard) { 'unknown' } else { $services -contains 2 })

if ($build -lt 22000) { $problems.Add('WSL offers nested virtualization only on Windows 11.') }
if ($env:PROCESSOR_ARCHITECTURE -ne 'AMD64') { $problems.Add('The node needs an x64 processor.') }
if ($insideVm) { $notes.Add('Windows runs inside a VM: the outer hypervisor must also expose nested virtualization.') }
if ($cpuVendor -match 'AMD' -and $build -ge 26100 -and $revision -ge 9711 -and $revision -lt 9818) {
    $notes.Add('This Windows build is in the range where KB5127648 broke nested virtualization on AMD. Install the current cumulative update.')
}

''
'== WSL =='
$policy = 'HKLM:\SOFTWARE\Policies\WSL'
$allowWsl = Read-Registry $policy 'AllowWSL'
$allowNested = Read-Registry $policy 'AllowNestedVirtualization'
Show-Fact 'Policy blocks WSL' ($allowWsl -eq 0 -and $null -ne $allowWsl)
Show-Fact 'Policy blocks nested VMs' ($allowNested -eq 0 -and $null -ne $allowNested)
if ($null -ne $allowWsl -and $allowWsl -eq 0) { $problems.Add('A company policy blocks WSL.') }
if ($null -ne $allowNested -and $allowNested -eq 0) { $problems.Add('A company policy turns nested virtualization off.') }

$settings = @{}
$configPath = Join-Path $env:USERPROFILE '.wslconfig'
if (Test-Path -LiteralPath $configPath) {
    foreach ($line in Get-Content -LiteralPath $configPath) {
        if ($line -match '^\s*([A-Za-z]+)\s*=\s*(.*?)\s*$') { $settings[$Matches[1].ToLowerInvariant()] = $Matches[2] }
    }
}
foreach ($name in 'nestedVirtualization', 'memory', 'processors', 'networkingMode', 'vmIdleTimeout', 'instanceIdleTimeout') {
    $value = $settings[$name.ToLowerInvariant()]
    if ($null -eq $value) { $value = 'default' } elseif ($value -notmatch '^[A-Za-z0-9-]{1,20}$') { $value = 'set' }
    Show-Fact ".wslconfig $name" $value
}
Show-Fact '.wslconfig custom kernel' ($settings.ContainsKey('kernel'))
if ($settings['nestedvirtualization'] -eq 'false') { $problems.Add('.wslconfig turns nested virtualization off.') }

$installPath = Read-Registry 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Lxss\MSI' 'InstallLocation'
$wsl = $null
if ($installPath) {
    $candidate = Join-Path $installPath 'wsl.exe'
    if (Test-Path -LiteralPath $candidate) { $wsl = $candidate }
}
Show-Fact 'WSL installed' ($null -ne $wsl)

$userKey = 'HKCU:\SOFTWARE\Microsoft\Windows\CurrentVersion\Lxss'
$default = Read-Registry $userKey 'DefaultDistribution'
$defaultVersion = $null
if ($default) { $defaultVersion = Read-Registry "$userKey\$default" 'Version' }
Show-Fact 'Default distribution' $(if ($default) { "present, WSL $defaultVersion" } else { 'none' })

$facts = @{}
if ($null -eq $wsl) {
    $problems.Add('The current WSL package is not installed. Installing it needs administrator rights: wsl --install')
} else {
    $version = Invoke-Wsl $wsl '--version'
    $numbers = @([regex]::Matches($version.Output, '\d+(\.\d+){2,3}(-\d+)?') | ForEach-Object { $_.Value })
    if ($numbers.Count -ge 2) {
        Show-Fact 'WSL version' $numbers[0]
        Show-Fact 'WSL kernel package' $numbers[1]
    }
    if ($version.TimedOut) {
        $problems.Add('WSL did not answer. Restart Windows and run this again.')
    } elseif (-not $default) {
        $problems.Add('No distribution to look inside. Install one with: wsl --install -d Ubuntu')
    } elseif ($defaultVersion -ne 2) {
        $problems.Add('The default distribution uses WSL 1. The node needs WSL 2.')
    } else {
        $script = $LinuxProbe -replace "`r", ''
        $encoded = [Convert]::ToBase64String([System.Text.Encoding]::ASCII.GetBytes($script + "`n"))
        $timer = [System.Diagnostics.Stopwatch]::StartNew()
        $result = Invoke-Wsl $wsl ('-u root --cd / -e sh -c "echo ' + $encoded + ' | base64 -d | sh"')
        $timer.Stop()
        foreach ($line in $result.Output -split "`n") {
            if ($line -match '^([a-z_A-Z0-9]+)=(.*?)\s*$') { $facts[$Matches[1]] = $Matches[2] }
        }
        ''
        '== Inside WSL =='
        Show-Fact 'Answered in (seconds)' ([math]::Round($timer.Elapsed.TotalSeconds, 1))
        if ($result.TimedOut) {
            $problems.Add('The distribution did not answer in time. Restart Windows and run this again.')
        } elseif (-not $facts.ContainsKey('done')) {
            $problems.Add("The Linux half did not finish (exit code $($result.ExitCode)).")
        }
        foreach ($name in 'kernel', 'stock_kernel', 'arch', 'cpu_virtualization', 'kvm_module', 'dev_kvm',
            'kvm_api', 'kvm_missing', 'kvm_realtime_clock', 'config_KVM', 'config_KVM_INTEL', 'config_KVM_AMD',
            'config_SECCOMP_FILTER', 'config_EPOLL', 'config_EVENTFD', 'config_TIMERFD', 'config_EXT4_FS',
            'config_VSOCKETS', 'config_VHOST_VSOCK', 'dev_vsock', 'kvm_nested', 'hyperv_nested_features',
            'clocksource', 'vcpus', 'memory_mib', 'global_ipv6') {
            if ($facts.ContainsKey($name)) { Show-Fact $name $facts[$name] }
        }
    }
}

if ($facts.ContainsKey('done')) {
    if ($facts['cpu_virtualization'] -eq 'missing') {
        $problems.Add('Windows does not pass virtualization through to WSL. Update Windows, and check it is enabled in the firmware.')
    } elseif ($facts['dev_kvm'] -ne 'present, opens read-write') {
        $problems.Add('/dev/kvm is not usable.')
    }
    if ($facts.ContainsKey('kvm_missing') -and $facts['kvm_missing'] -ne 'none') {
        $problems.Add('KVM lacks capabilities Firecracker requires.')
    }
    foreach ($option in 'SECCOMP_FILTER', 'EPOLL', 'EVENTFD', 'TIMERFD', 'EXT4_FS') {
        if ($facts["config_$option"] -eq 'no') { $problems.Add("The kernel was built without CONFIG_$option.") }
    }
    if ($facts.ContainsKey('kvm_realtime_clock') -and $facts['kvm_realtime_clock'] -ne 'yes') {
        $notes.Add('KVM does not report a real-time clock: resuming a suspended computer may fail.')
    }
    if ($facts['global_ipv6'] -eq 'yes') {
        $notes.Add('WSL has a public IPv6 address: devices at home may be reachable through it.')
    }
    if ([int]$facts['memory_mib'] -lt 6000) { $notes.Add('WSL has under 6 GB of memory: room for one 2 GB computer, perhaps two.') }
}

''
'== Result =='
if ($problems.Count -eq 0) { 'READY: this PC has what Firecracker needs. The next step is to boot one.' } else { 'NOT READY:' }
foreach ($problem in $problems) { "  - $problem" }
foreach ($note in $notes) { "  note: $note" }
