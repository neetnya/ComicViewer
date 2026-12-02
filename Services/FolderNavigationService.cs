using System.IO;
using System.Linq;
using System.Runtime.InteropServices;
using ComicViewer.Models;

namespace ComicViewer.Services;

/// <summary>
/// 文件夹层级导航服务：负责列出同级/子文件夹、切换当前查看目录、
/// 在末页/末张点击左键时进入下一个同级文件夹。
/// </summary>
public static class FolderNavigationService
{
    private static readonly HashSet<string> ImageExtSet =
        new(AppConfig.ImageExtensions, StringComparer.OrdinalIgnoreCase);

    // 直接在 OS 目录枚举阶段跳过隐藏文件，避免对每个文件额外发起 File.GetAttributes 系统调用。
    // 不过滤 System 属性，避免误屏蔽用户图片。
    private static readonly EnumerationOptions ImageFileEnumOptions = new()
    {
        AttributesToSkip = FileAttributes.Hidden,
        IgnoreInaccessible = true,
        RecurseSubdirectories = false,
    };

    private static readonly EnumerationOptions SubFolderEnumOptions = new()
    {
        AttributesToSkip = FileAttributes.Hidden | FileAttributes.System,
        IgnoreInaccessible = true,
        RecurseSubdirectories = false,
    };

    /// <summary>判断文件是否为支持的图片（按扩展名）。</summary>
    public static bool IsImageFile(string path)
    {
        var ext = Path.GetExtension(path);
        return ImageExtSet.Contains(ext);
    }

    /// <summary>
    /// 列出指定文件夹下所有图片（不递归子文件夹），按名称自然排序。
    /// </summary>
    public static List<string> ListImages(string folder)
    {
        if (!Directory.Exists(folder))
            return [];

        try
        {
            return Directory.EnumerateFiles(folder, "*", ImageFileEnumOptions)
                .Where(IsImageFile)
                .OrderByNaturalPath()
                .ToList();
        }
        catch
        {
            return [];
        }
    }

    /// <summary>
    /// 统计文件夹内图片数量（不递归、不排序），供侧栏显示张数。
    /// </summary>
    public static int CountImages(string folder)
    {
        if (!Directory.Exists(folder))
            return 0;

        try
        {
            var n = 0;
            foreach (var f in Directory.EnumerateFiles(folder, "*", ImageFileEnumOptions))
            {
                if (IsImageFile(f))
                    n++;
            }
            return n;
        }
        catch
        {
            return 0;
        }
    }

    /// <summary>判断文件是否为隐藏属性（不过滤 System，避免误屏蔽用户图片）。</summary>
    public static bool IsHidden(string path)
    {
        try
        {
            var attr = File.GetAttributes(path);
            return (attr & FileAttributes.Hidden) != 0;
        }
        catch
        {
            return false;
        }
    }

    /// <summary>判断目录是否为隐藏或系统目录（用于过滤 .Bin 等系统目录）。</summary>
    public static bool IsHiddenOrSystemDir(string path)
    {
        try
        {
            var attr = File.GetAttributes(path);
            return (attr & (FileAttributes.Hidden | FileAttributes.System)) != 0;
        }
        catch
        {
            return false;
        }
    }

    /// <summary>
    /// 获取所有可用磁盘根目录（如 C:\ D:\），用于未打开文件夹时显示计算机目录。
    /// </summary>
    public static List<string> ListLogicalDrives()
    {
        try
        {
            return DriveInfo.GetDrives()
                .Where(d => d.IsReady)
                .Select(d => d.RootDirectory.FullName)
                .ToList();
        }
        catch
        {
            return [];
        }
    }

    /// <summary>
    /// 列出指定文件夹下的子目录（不递归，非隐藏、非系统），按名称自然排序。
    /// </summary>
    public static List<string> ListSubFolders(string folder)
    {
        if (!Directory.Exists(folder))
            return [];

        try
        {
            return Directory.EnumerateDirectories(folder, "*", SubFolderEnumOptions)
                .OrderByNaturalPath()
                .ToList();
        }
        catch
        {
            return [];
        }
    }

    /// <summary>
    /// 获取同级文件夹列表（用于末页跳转），按名称自然排序。
    /// </summary>
    public static List<string> ListSiblingFolders(string currentFolder)
    {
        var parent = Directory.GetParent(currentFolder);
        if (parent == null || !parent.Exists)
            return [];

        try
        {
            return parent.EnumerateDirectories("*", SubFolderEnumOptions)
                .Select(d => d.FullName)
                .OrderByNaturalPath()
                .ToList();
        }
        catch
        {
            return [];
        }
    }

    /// <summary>
    /// 获取下一个同级文件夹（末页自动跳转用）。
    /// 返回 null 表示没有下一个文件夹。
    /// </summary>
    public static string? GetNextSiblingFolder(string currentFolder)
    {
        var siblings = ListSiblingFolders(currentFolder);
        var idx = siblings.FindIndex(s =>
            string.Equals(s, currentFolder, StringComparison.OrdinalIgnoreCase));
        if (idx >= 0 && idx + 1 < siblings.Count)
            return siblings[idx + 1];
        return null;
    }

    /// <summary>获取上一个同级文件夹。</summary>
    public static string? GetPrevSiblingFolder(string currentFolder)
    {
        var siblings = ListSiblingFolders(currentFolder);
        var idx = siblings.FindIndex(s =>
            string.Equals(s, currentFolder, StringComparison.OrdinalIgnoreCase));
        if (idx > 0)
            return siblings[idx - 1];
        return null;
    }

    /// <summary>自然排序（Windows 资源管理器风格），正确处理数字（仅提取一次文件名，避免 O(N log N) 重复分配）。</summary>
    private static IEnumerable<string> OrderByNaturalPath(this IEnumerable<string> paths)
    {
        return paths.OrderBy(Path.GetFileName, NaturalNameComparer.Instance);
    }

    /// <summary>自然文件名比较器。</summary>
    private sealed class NaturalNameComparer : IComparer<string?>
    {
        public static readonly NaturalNameComparer Instance = new();

        public int Compare(string? x, string? y)
        {
            if (x is null && y is null) return 0;
            if (x is null) return -1;
            if (y is null) return 1;
            return StrCmpLogicalW(x, y);
        }

        [DllImport("shlwapi.dll", CharSet = CharSet.Unicode, ExactSpelling = true)]
        private static extern int StrCmpLogicalW(string x, string y);
    }
}
