use super::*;
use crate::scheduler::Limits;
use std::fs;

#[test]
fn limits_permissions_are_file_only_and_survive_retention_updates() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("temporary home");
    fs::create_dir_all(home.join("jobs"))?;
    fs::write(home.join("release.pub"), "test")?;
    // Exercise the installer on synthetic data with a resolvable test SID.
    // No service is installed on the development machine.
    grant_limits(&home, "*S-1-5-19")?;
    Limits::set_retention(&home, 7)?;
    Limits::set_retention(&home, 0)?;
    let result = std::process::Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            r#"
            $ErrorActionPreference = 'Stop'
            function Get-TestGrants($path) {
                (Get-Acl -LiteralPath $path).GetAccessRules($true, $false,
                    [System.Security.Principal.SecurityIdentifier]) |
                    Where-Object { $_.IdentityReference.Value -eq 'S-1-5-19' }
            }
            $rules = @(Get-TestGrants (Join-Path $env:RR_HOME 'limits.json'))
            if ($rules.Count -ne 1 -or $rules[0].AccessControlType -ne 'Allow') {exit 1}
            $rights = $rules[0].FileSystemRights
            $rw = [System.Security.AccessControl.FileSystemRights]'Read,Write'
            if (($rights -band $rw) -ne $rw -or ($rights -band 0x10000)) {exit 2}
            if ((Get-TestGrants $env:RR_HOME) -or
                (Get-TestGrants (Join-Path $env:RR_HOME 'release.pub'))) {exit 3}
        "#,
        ])
        .env("RR_HOME", &home)
        .status()?;
    ensure!(result.success(), "unexpected file permissions: {result}");
    Ok(())
}
