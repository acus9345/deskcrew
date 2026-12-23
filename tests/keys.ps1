# A window that records the keys it gets as a game would read them: with their scan codes. It is
# shown without taking the keyboard.
param([string]$Title, [string]$Log, [int]$X = 200, [int]$Y = 120)
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
$parts = @('System.Windows.Forms')
if ($PSVersionTable.PSVersion.Major -ge 6) { $parts += 'System.Windows.Forms.Primitives', 'System.ComponentModel.Primitives', 'System.Runtime' }
Add-Type -ReferencedAssemblies $parts -TypeDefinition @'
public class KeyForm : System.Windows.Forms.Form {
    public string Log;
    protected override bool ShowWithoutActivation { get { return true; } }
    protected override void WndProc(ref System.Windows.Forms.Message m) {
        bool down = m.Msg == 0x100 || m.Msg == 0x104, up = m.Msg == 0x101 || m.Msg == 0x105;
        if (Log != null && (down || up)) {
            long bits = m.LParam.ToInt64();
            string line = (down ? "down " : "up ") + m.WParam.ToInt64().ToString("x") + " scan " + ((bits >> 16) & 0xff).ToString("x") + ((bits >> 24 & 1) == 1 ? " extended" : "");
            System.IO.File.AppendAllText(Log, line + "\n");
        }
        base.WndProc(ref m);
    }
}
'@
$form = New-Object KeyForm
$form.Text = $Title
$form.StartPosition = 'Manual'
$form.Location = New-Object System.Drawing.Point($X, $Y)
$form.ClientSize = New-Object System.Drawing.Size(320, 200)
$form.Log = $Log
$form.Add_Shown({ [System.IO.File]::AppendAllText($Log, "ready`n") })
[System.Windows.Forms.Application]::Run($form)
