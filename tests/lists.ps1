# Lists longer than their box, in a window and in a dialog of it, for the desktop tests. Run by
# Windows PowerShell it shows the lists of the .NET Framework, by PowerShell 7 those of modern .NET:
# the two speak to accessibility differently. It records everything that reaches it, and never takes
# the keyboard.
param([string]$Title, [string]$Log, [int]$X = 200, [int]$Y = 120)
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
[System.Windows.Forms.Application]::EnableVisualStyles()
function Note([string]$text) { [System.IO.File]::AppendAllText($Log, "$text`n") }

$parts = @('System.Windows.Forms')
if ($PSVersionTable.PSVersion.Major -ge 6) { $parts += 'System.Windows.Forms.Primitives', 'System.ComponentModel.Primitives', 'System.Runtime' }
Add-Type -ReferencedAssemblies $parts -TypeDefinition 'public class QuietForm : System.Windows.Forms.Form { protected override bool ShowWithoutActivation { get { return true; } } }'

$form = New-Object QuietForm
$form.Text = $Title
$form.StartPosition = 'Manual'
$form.Location = New-Object System.Drawing.Point($X, $Y)
$form.ClientSize = New-Object System.Drawing.Size(300, 410)

$pick = New-Object System.Windows.Forms.Button
$pick.Text = 'Pick'; $pick.Location = New-Object System.Drawing.Point(10, 10)
$form.Controls.Add($pick)

$berries = New-Object System.Windows.Forms.ListView
$berries.Name = 'Berries'; $berries.AccessibleName = 'Berries'; $berries.View = 'Details'; $berries.FullRowSelect = $true
$berries.Location = New-Object System.Drawing.Point(10, 45); $berries.Size = New-Object System.Drawing.Size(200, 120)
[void]$berries.Columns.Add('Berry', 100); [void]$berries.Columns.Add('Count', 60)
foreach ($i in 1..60) { [void]$berries.Items.Add("Berry $i").SubItems.Add("$($i + 100)") }
$berries.Add_SelectedIndexChanged({ foreach ($item in $berries.SelectedItems) { Note "berry $($item.Text)"; Note "top $($berries.TopItem.Text)" } })
$form.Controls.Add($berries)
# A second list whose last row shows only its top third, above a scroll bar: its rows are so wide
# that their middle lies outside the window.
$short = New-Object System.Windows.Forms.ListView
$short.Name = 'Cherries'; $short.AccessibleName = 'Cherries'; $short.View = 'Details'; $short.FullRowSelect = $true
$short.Location = New-Object System.Drawing.Point(215, 45); $short.Size = New-Object System.Drawing.Size(80, 120)
[void]$short.Columns.Add('Cherry', 400)
foreach ($i in 1..30) { [void]$short.Items.Add("Cherry $i") }
$short.Add_SelectedIndexChanged({ foreach ($item in $short.SelectedItems) { Note "cherry $($item.Text)" } })
$form.Controls.Add($short)
$form.Add_Load({
    $row = $short.GetItemRect(3)
    $short.Height += $row.Top + [int]($row.Height / 3) - $short.ClientSize.Height
})

# A right-to-left list, which counts from its right edge.
$dates = New-Object System.Windows.Forms.ListView
$dates.Name = 'Dates'; $dates.AccessibleName = 'Dates'; $dates.View = 'Details'; $dates.FullRowSelect = $true
$dates.RightToLeft = 'Yes'; $dates.RightToLeftLayout = $true
$dates.Location = New-Object System.Drawing.Point(10, 295); $dates.Size = New-Object System.Drawing.Size(150, 105)
[void]$dates.Columns.Add('Date', 100)
foreach ($i in 1..30) { [void]$dates.Items.Add("Date $i") }
$dates.Add_SelectedIndexChanged({ foreach ($item in $dates.SelectedItems) { Note "date $($item.Text)" } })
$form.Controls.Add($dates)

# Where rows below the list's box would lie: a press aimed there by mistake lands on it.
$under = New-Object System.Windows.Forms.Panel
$under.Location = New-Object System.Drawing.Point(10, 170); $under.Size = New-Object System.Drawing.Size(280, 120)
$under.Add_MouseDown({ Note 'missed' })
$form.Controls.Add($under)

$dialog = New-Object QuietForm
$dialog.Text = "Pick one $Title"; $dialog.StartPosition = 'Manual'; $dialog.Owner = $form
$dialog.Location = New-Object System.Drawing.Point(($X + 340), ($Y + 60)); $dialog.ClientSize = New-Object System.Drawing.Size(220, 160)
$names = New-Object System.Windows.Forms.ListBox
$names.Name = 'Names'; $names.AccessibleName = 'Names'; $names.Location = New-Object System.Drawing.Point(10, 10); $names.Size = New-Object System.Drawing.Size(150, 80)
foreach ($i in 1..60) { [void]$names.Items.Add("Person $i") }
$names.Add_SelectedIndexChanged({ Note "name $($names.SelectedItem)" })
$dialog.Controls.Add($names)
$accept = New-Object System.Windows.Forms.Button
$accept.Text = 'Accept'; $accept.Location = New-Object System.Drawing.Point(10, 110)
$accept.Add_Click({ Note 'accepted' })
$held = New-Object System.Diagnostics.Stopwatch
$accept.Add_MouseDown({ $held.Restart(); Note "press $($_.Button) keys=$([System.Windows.Forms.Control]::ModifierKeys)" })
$accept.Add_MouseMove({ Note 'over' })
$accept.Add_MouseWheel({ Note "wheel $($_.Delta)" })
$accept.Add_MouseUp({ if ($held.ElapsedMilliseconds -ge 500) { Note "long $($_.Button)" } })
$dialog.Controls.Add($accept)
# A press meant for the dialog that went to the window under it by mistake.
$form.Add_MouseDown({ Note 'missed' })
$pick.Add_Click({ $dialog.Show(); Note 'dialog open' })

$form.Add_Shown({ Note 'ready' })
[System.Windows.Forms.Application]::Run($form)
