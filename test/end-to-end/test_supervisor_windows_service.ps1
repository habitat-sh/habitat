BeforeAll {
    hab pkg install core/windows-service

    # The Supervisor reports a service as up as soon as its process is spawned,
    # which can be a few seconds before nginx binds its port. Retry until nginx
    # responds. Use 127.0.0.1 because nginx only listens on IPv4 and "localhost"
    # resolves to ::1 first, which adds a ~2 second refused-connection delay.
    function Get-NginxServerHeader($Timeout = 30) {
        $deadline = (Get-Date).AddSeconds($Timeout)
        while ($true) {
            try {
                return [string](Invoke-WebRequest "http://127.0.0.1" -UseBasicParsing).Headers.Server
            }
            # This will error with a 403 because nginx is not running any sites
            catch [Microsoft.PowerShell.Commands.HttpResponseException] {
                return [string]$_.Exception.Response.Headers.Server
            }
            catch [System.Net.Http.HttpRequestException] {
                if ((Get-Date) -ge $deadline) { throw }
                Start-Sleep -Milliseconds 500
            }
        }
    }
}

Describe "Habitat Windows Service" {
    It "Starts the service" {
        Start-Service Habitat
        Wait-Supervisor -Timeout 45
        (Invoke-WebRequest "http://localhost:9631/butterfly" -UseBasicParsing).StatusCode | Should -Be 200
    }
    It "Stops the service" {
        Stop-Service Habitat
        Get-Process hab-sup -ErrorAction SilentlyContinue | Should -Be $null
        Get-Process hab-launch -ErrorAction SilentlyContinue | Should -Be $null
    }

    Context "Running a service with current launcher" {
        BeforeAll {
            Stop-Service Habitat
            Remove-Item "c:\hab\svc\windows-service\logs\habitat.log"
            Start-Service Habitat
            Wait-Supervisor -Timeout 45
            hab svc load core/nginx --channel stable
            Wait-SupervisorService nginx
        }

        It "Runs nginx" {
            Get-NginxServerHeader | Should -BeLike "nginx/*"
        }

        It "Runs service as system" {
            "c:\hab\svc\windows-service\logs\habitat.log" | Should -FileContentMatch "Starting service as user=system"
        }

        AfterAll {
            hab svc unload core/nginx
            Start-Sleep -Seconds 3 # tears
            Stop-Service Habitat
        }
    }
}
