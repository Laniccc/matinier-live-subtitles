using System;
using System.Diagnostics;
using System.IO;
using System.IO.Compression;
using System.Reflection;
using System.Threading;
using System.Windows.Forms;
using Microsoft.Win32;

internal static class Setup
{
    private const string App = "Matinier";
    private const string MainFile = "matinier-desktop.exe";
    private const string Marker = ".matinier-installation";
    private const string UninstallKey = @"Software\Microsoft\Windows\CurrentVersion\Uninstall\Matinier";
    private static readonly string Programs = Path.Combine(
        Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "Programs");
    private static readonly string Install = Path.Combine(Programs, App);
    private static readonly string Shortcut = Path.Combine(
        Environment.GetFolderPath(Environment.SpecialFolder.Programs), App + ".lnk");

    [STAThread]
    private static int Main(string[] args)
    {
#if UNINSTALL
        if (args.Length == 0)
            return LaunchUninstaller();
#endif
        bool verify = args.Length == 1 && args[0] == "--verify";
        using (var gate = new Mutex(false, @"Local\MatinierSetup"))
        {
            try
            {
                try { if (!gate.WaitOne(0)) throw new InvalidOperationException("Matinier 安装程序已在运行。"); }
                catch (AbandonedMutexException) { }
#if UNINSTALL
                if (args.Length != 2 || args[0] != "--remove") return 2;
                WaitForLauncher(Int32.Parse(args[1]));
                Remove();
#else
                if (!verify && args.Length != 0) return 2;
                if (verify) VerifyPackage();
                else InstallPackage();
#endif
                return 0;
            }
            catch (Exception error)
            {
                if (!verify) MessageBox.Show(error.Message, App, MessageBoxButtons.OK, MessageBoxIcon.Error);
                return 1;
            }
        }
    }

    private static void EnsureClosed()
    {
        Process[] processes = Process.GetProcessesByName("matinier-desktop");
        foreach (Process process in processes) process.Dispose();
        if (processes.Length != 0)
            throw new InvalidOperationException("请从系统托盘退出 Matinier，再继续。");
    }

    private static void RequireManagedInstall()
    {
        if (Directory.Exists(Programs) &&
            (File.GetAttributes(Programs) & FileAttributes.ReparsePoint) != 0)
            throw new InvalidOperationException("安装位置是重解析点。");
        if (Directory.Exists(Install) && ((File.GetAttributes(Install) & FileAttributes.ReparsePoint) != 0 ||
            !File.Exists(Path.Combine(Install, Marker))))
            throw new InvalidOperationException("安装位置已被其他文件占用。");
    }

#if UNINSTALL
    private static int LaunchUninstaller()
    {
        try
        {
            string current = Assembly.GetExecutingAssembly().Location;
            if (!String.Equals(current, Path.Combine(Install, "Uninstall.exe"),
                               StringComparison.OrdinalIgnoreCase)) return 2;
            if (MessageBox.Show("卸载 Matinier？字幕历史和已保存的密钥会保留。", App,
                MessageBoxButtons.YesNo, MessageBoxIcon.Question) != DialogResult.Yes) return 0;
            string temporary = Path.Combine(Path.GetTempPath(), "Matinier-Uninstall-" + Guid.NewGuid().ToString("N") + ".exe");
            File.Copy(current, temporary);
            using (Process.Start(temporary, "--remove " + Process.GetCurrentProcess().Id)) { }
            return 0;
        }
        catch (Exception error)
        {
            MessageBox.Show(error.Message, App, MessageBoxButtons.OK, MessageBoxIcon.Error);
            return 1;
        }
    }

    private static void WaitForLauncher(int pid)
    {
        Process parent;
        try { parent = Process.GetProcessById(pid); }
        catch (ArgumentException) { return; }
        using (parent)
            if (!parent.WaitForExit(5000)) throw new InvalidOperationException("卸载程序仍在运行。");
    }

    private static void Remove()
    {
        EnsureClosed();
        RequireManagedInstall();
        if (Directory.Exists(Install)) Directory.Delete(Install, true);
        if (File.Exists(Shortcut)) File.Delete(Shortcut);
        Registry.CurrentUser.DeleteSubKeyTree(UninstallKey, false);
        MessageBox.Show("Matinier 已卸载。", App);
    }
#else
    private static bool HasWebView2()
    {
        const string key = @"Software\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}";
        foreach (RegistryHive hive in new[] { RegistryHive.CurrentUser, RegistryHive.LocalMachine })
            foreach (RegistryView view in new[] { RegistryView.Registry32, RegistryView.Registry64 })
                using (RegistryKey root = RegistryKey.OpenBaseKey(hive, view))
                using (RegistryKey client = root.OpenSubKey(key))
                {
                    Version version;
                    if (client != null && Version.TryParse(client.GetValue("pv") as string, out version) &&
                        version.Major > 0) return true;
                }
        return false;
    }

    private static void Extract(string destination)
    {
        string root = destination + Path.DirectorySeparatorChar;
        using (Stream payload = Assembly.GetExecutingAssembly().GetManifestResourceStream("Matinier.Runtime"))
        using (var archive = new ZipArchive(payload, ZipArchiveMode.Read))
            foreach (ZipArchiveEntry entry in archive.Entries)
            {
                string path = Path.GetFullPath(Path.Combine(destination, entry.FullName));
                if (!path.StartsWith(root, StringComparison.OrdinalIgnoreCase) ||
                    entry.FullName.IndexOf(':') >= 0)
                    throw new InvalidDataException("安装包中存在无效路径。");
                if (String.IsNullOrEmpty(entry.Name)) Directory.CreateDirectory(path);
                else
                {
                    Directory.CreateDirectory(Path.GetDirectoryName(path));
                    entry.ExtractToFile(path);
                }
            }
        foreach (string file in new[] {MainFile, "Uninstall.exe", @"sidecar\python.exe", @"desktop\sidecar\schema-v1.sql"})
            if (!File.Exists(Path.Combine(destination, file))) throw new InvalidDataException("安装包缺少运行文件。");
        File.WriteAllText(Path.Combine(destination, Marker), App);
    }

    private static void VerifyPackage()
    {
        string staging = Path.Combine(Path.GetTempPath(), "Matinier-Verify-" + Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(staging);
        try
        {
            Extract(staging);
            var python = new ProcessStartInfo(Path.Combine(staging, @"sidecar\python.exe"),
                "-I -B -c \"import httpx, app.desktop.history, app.desktop.runtime; " +
                "from app.desktop.ingress import sessions; from app.desktop.config import Connect; " +
                "from app.desktop.text_translation import MODEL; assert MODEL == 'qwen-mt-lite'; " +
                "assert sessions(Connect('start','fixture','beijing','ja','zh'),'fixture',None,None)[1]\"");
            python.UseShellExecute = false;
            python.CreateNoWindow = true;
            python.WorkingDirectory = staging;
            using (Process process = Process.Start(python))
            {
                if (!process.WaitForExit(20000))
                {
                    process.Kill();
                    process.WaitForExit();
                    throw new InvalidOperationException("Sidecar 验证超时。");
                }
                if (process.ExitCode != 0) throw new InvalidOperationException("Sidecar 验证失败。");
            }
        }
        finally { Directory.Delete(staging, true); }
    }

    private static void InstallPackage()
    {
        EnsureClosed();
        RequireManagedInstall();
        if (!HasWebView2())
        {
            if (MessageBox.Show("缺少 Microsoft Edge WebView2 Runtime。打开微软下载页，安装后重新运行本程序。",
                App, MessageBoxButtons.OKCancel, MessageBoxIcon.Information) == DialogResult.OK)
                Process.Start("https://developer.microsoft.com/microsoft-edge/webview2/");
            return;
        }
        if (MessageBox.Show("为当前 Windows 用户安装 Matinier？", App,
            MessageBoxButtons.YesNo, MessageBoxIcon.Question) != DialogResult.Yes) return;
        Directory.CreateDirectory(Programs);
        string staging = Path.Combine(Programs, "Matinier-staging-" + Guid.NewGuid().ToString("N"));
        string previous = staging + "-previous";
        Directory.CreateDirectory(staging);
        try
        {
            Extract(staging);
            EnsureClosed();
            RequireManagedInstall();
            if (Directory.Exists(Install)) Directory.Move(Install, previous);
            try { Directory.Move(staging, Install); }
            catch
            {
                if (Directory.Exists(previous)) Directory.Move(previous, Install);
                throw;
            }
        }
        finally { if (Directory.Exists(staging)) Directory.Delete(staging, true); }

        string main = Path.Combine(Install, MainFile);
        Directory.CreateDirectory(Path.GetDirectoryName(Shortcut));
        dynamic shell = Activator.CreateInstance(Type.GetTypeFromProgID("WScript.Shell"));
        dynamic link = shell.CreateShortcut(Shortcut);
        link.TargetPath = main;
        link.WorkingDirectory = Install;
        link.Save();
        using (RegistryKey registration = Registry.CurrentUser.CreateSubKey(UninstallKey))
        {
            registration.SetValue("DisplayName", App);
            registration.SetValue("DisplayVersion", Assembly.GetExecutingAssembly().GetName().Version.ToString(3));
            registration.SetValue("InstallLocation", Install);
            registration.SetValue("DisplayIcon", main);
            registration.SetValue("UninstallString", "\"" + Path.Combine(Install, "Uninstall.exe") + "\"");
            registration.SetValue("NoModify", 1);
            registration.SetValue("NoRepair", 1);
        }
        if (Directory.Exists(previous)) Directory.Delete(previous, true);
        if (MessageBox.Show("安装完成。启动 Matinier？", App, MessageBoxButtons.YesNo) == DialogResult.Yes)
            Process.Start(new ProcessStartInfo(main) { WorkingDirectory = Install });
    }
#endif
}
