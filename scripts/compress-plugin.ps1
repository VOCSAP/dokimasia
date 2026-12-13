param(
    [Parameter(Mandatory = $true)][string]$Source,
    [Parameter(Mandatory = $true)][string]$Destination
)
# Without this a failed compression still exits 0 under -File.
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.IO.Compression, System.IO.Compression.FileSystem

# Entry by entry: Compress-Archive on Windows PowerShell 5.1 stores names with '\'.
$root = Get-Item -LiteralPath $Source
$prefix = $root.Parent.FullName.Length + 1
$archive = [IO.Compression.ZipFile]::Open($Destination, [IO.Compression.ZipArchiveMode]::Create)
try {
    foreach ($file in Get-ChildItem -LiteralPath $root.FullName -Recurse -File -Force) {
        $name = $file.FullName.Substring($prefix).Replace('\', '/')
        [void][IO.Compression.ZipFileExtensions]::CreateEntryFromFile($archive, $file.FullName, $name, [IO.Compression.CompressionLevel]::Optimal)
    }
}
finally {
    $archive.Dispose()
}
