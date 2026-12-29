using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Drawing;
using System.Drawing.Drawing2D;
using System.Drawing.Imaging;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;
using System.Threading.Tasks;
using System.Windows.Automation;
using System.Web.Script.Serialization;

namespace KikiCua
{
    public static class NativeBridge
    {
        private static bool _initialized = false;
        private static bool _selfElevated = false;
        private static Font _overlayFont = null;
        private static Bitmap _reuseSrcBmp = null;
        private static Bitmap _reuseOutBmp = null;
        private static readonly MemoryStream _reusePngStream = new MemoryStream(512 * 1024);
        private static ImageCodecInfo _jpegCodec = null;
        private static bool _jpegCodecResolved = false;

        private const int SM_XVIRTUALSCREEN = 76;
        private const int SM_YVIRTUALSCREEN = 77;
        private const int SM_CXVIRTUALSCREEN = 78;
        private const int SM_CYVIRTUALSCREEN = 79;

        private const uint GA_ROOT = 2;
        private const uint PROCESS_QUERY_LIMITED_INFORMATION = 0x1000;
        private const uint TOKEN_QUERY = 0x0008;
        private const int TokenElevationClass = 20;
        private const int DWMWA_CLOAKED = 14;

        [StructLayout(LayoutKind.Sequential)]
        public struct POINT
        {
            public int X;
            public int Y;
        }

        [StructLayout(LayoutKind.Sequential)]
        public struct RECT
        {
            public int Left;
            public int Top;
            public int Right;
            public int Bottom;
        }

        [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Auto)]
        private struct MONITORINFOEX
        {
            public int cbSize;
            public RECT rcMonitor;
            public RECT rcWork;
            public uint dwFlags;
            [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 32)]
            public string szDevice;
        }

        private delegate bool MonitorEnumProc(IntPtr hMonitor, IntPtr hdcMonitor, ref RECT lprcMonitor, IntPtr dwData);
        private delegate bool EnumWindowsProc(IntPtr hWnd, IntPtr lParam);

        [DllImport("user32.dll", SetLastError = true)]
        private static extern bool SetProcessDpiAwarenessContext(IntPtr value);

        [DllImport("shcore.dll")]
        private static extern int SetProcessDpiAwareness(int awareness);

        [DllImport("user32.dll")]
        private static extern bool SetProcessDPIAware();

        [DllImport("user32.dll")]
        private static extern int GetSystemMetrics(int nIndex);

        [DllImport("user32.dll")]
        private static extern bool EnumDisplayMonitors(IntPtr hdc, IntPtr lprcClip, MonitorEnumProc lpfnEnum, IntPtr dwData);

        [DllImport("user32.dll", CharSet = CharSet.Auto)]
        private static extern bool GetMonitorInfo(IntPtr hMonitor, ref MONITORINFOEX lpmi);

        [DllImport("shcore.dll")]
        private static extern int GetDpiForMonitor(IntPtr hmonitor, int dpiType, out uint dpiX, out uint dpiY);

        [DllImport("user32.dll")]
        private static extern uint GetDpiForWindow(IntPtr hwnd);

        [DllImport("user32.dll")]
        private static extern bool GetCursorPos(out POINT lpPoint);

        [DllImport("user32.dll", CharSet = CharSet.Unicode)]
        private static extern IntPtr FindWindow(string lpClassName, string lpWindowName);

        [DllImport("user32.dll")]
        private static extern IntPtr GetForegroundWindow();

        [DllImport("user32.dll")]
        private static extern IntPtr WindowFromPoint(POINT Point);

        [DllImport("user32.dll")]
        private static extern IntPtr GetAncestor(IntPtr hwnd, uint gaFlags);

        [DllImport("user32.dll")]
        private static extern bool EnumWindows(EnumWindowsProc lpEnumFunc, IntPtr lParam);

        [DllImport("user32.dll")]
        private static extern bool IsWindow(IntPtr hWnd);

        [DllImport("user32.dll")]
        private static extern bool IsWindowVisible(IntPtr hWnd);

        [DllImport("user32.dll")]
        private static extern bool IsIconic(IntPtr hWnd);

        [DllImport("user32.dll")]
        private static extern bool IsZoomed(IntPtr hWnd);

        [DllImport("user32.dll", CharSet = CharSet.Unicode)]
        private static extern int GetWindowText(IntPtr hWnd, StringBuilder lpString, int nMaxCount);

        [DllImport("user32.dll", CharSet = CharSet.Unicode)]
        private static extern int GetWindowTextLength(IntPtr hWnd);

        [DllImport("user32.dll", CharSet = CharSet.Unicode)]
        private static extern int GetClassName(IntPtr hWnd, StringBuilder lpClassName, int nMaxCount);

        [DllImport("user32.dll")]
        private static extern bool GetWindowRect(IntPtr hWnd, out RECT lpRect);

        [DllImport("user32.dll")]
        private static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint lpdwProcessId);

        [DllImport("user32.dll")]
        private static extern IntPtr GetDC(IntPtr hWnd);

        [DllImport("user32.dll")]
        private static extern int ReleaseDC(IntPtr hWnd, IntPtr hDC);

        [DllImport("gdi32.dll")]
        private static extern int SetStretchBltMode(IntPtr hdc, int iStretchMode);

        [DllImport("gdi32.dll")]
        private static extern bool SetBrushOrgEx(IntPtr hdc, int nXOrg, int nYOrg, IntPtr lppt);

        [DllImport("gdi32.dll")]
        private static extern bool StretchBlt(IntPtr hdcDest, int nXOriginDest, int nYOriginDest, int nWidthDest, int nHeightDest, IntPtr hdcSrc, int nXOriginSrc, int nYOriginSrc, int nWidthSrc, int nHeightSrc, uint dwRop);

        [DllImport("user32.dll")]
        private static extern bool PrintWindow(IntPtr hwnd, IntPtr hdcBlt, uint nFlags);

        [DllImport("dwmapi.dll")]
        private static extern int DwmGetWindowAttribute(IntPtr hwnd, int dwAttribute, out int pvAttribute, int cbAttribute);

        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern IntPtr OpenProcess(uint processAccess, bool bInheritHandle, uint processId);

        [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        private static extern bool QueryFullProcessImageName(IntPtr hProcess, uint dwFlags, StringBuilder lpExeName, ref int lpdwSize);

        [DllImport("kernel32.dll")]
        private static extern IntPtr GetCurrentProcess();

        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern bool CloseHandle(IntPtr hObject);

        [DllImport("advapi32.dll", SetLastError = true)]
        private static extern bool OpenProcessToken(IntPtr ProcessHandle, uint DesiredAccess, out IntPtr TokenHandle);

        [DllImport("advapi32.dll", SetLastError = true)]
        private static extern bool GetTokenInformation(IntPtr TokenHandle, int TokenInformationClass, out int TokenInformation, int TokenInformationLength, out int ReturnLength);

        public static void EnsureInitialized()
        {
            if (_initialized) return;
            _initialized = true;
            try
            {
                if (!SetProcessDpiAwarenessContext(new IntPtr(-4)))
                {
                    try { SetProcessDpiAwareness(2); }
                    catch { SetProcessDPIAware(); }
                }
            }
            catch
            {
                try { SetProcessDpiAwareness(2); }
                catch { try { SetProcessDPIAware(); } catch { } }
            }
            _selfElevated = QueryProcessElevated(GetCurrentProcess(), false);
            try
            {
                _overlayFont = new Font(FontFamily.GenericMonospace, 8.5f, FontStyle.Bold);
            }
            catch { }
        }

        private static bool QueryProcessElevated(IntPtr hProcess, bool closeProcess)
        {
            IntPtr hToken = IntPtr.Zero;
            try
            {
                if (!OpenProcessToken(hProcess, TOKEN_QUERY, out hToken) || hToken == IntPtr.Zero)
                {
                    int err = Marshal.GetLastWin32Error();
                    return err == 5;
                }
                int elevation = 0;
                int retLen = 0;
                if (GetTokenInformation(hToken, TokenElevationClass, out elevation, sizeof(int), out retLen))
                {
                    return elevation != 0;
                }
                return false;
            }
            catch
            {
                return false;
            }
            finally
            {
                if (hToken != IntPtr.Zero) CloseHandle(hToken);
                if (closeProcess && hProcess != IntPtr.Zero) CloseHandle(hProcess);
            }
        }

        public static bool IsHwndElevated(IntPtr hwnd, out uint pid, out string procName)
        {
            pid = 0;
            procName = "";
            if (hwnd == IntPtr.Zero) return false;
            GetWindowThreadProcessId(hwnd, out pid);
            if (pid == 0) return false;

            IntPtr hProc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid);
            if (hProc == IntPtr.Zero)
            {
                int err = Marshal.GetLastWin32Error();
                return err == 5;
            }
            StringBuilder exeSb = new StringBuilder(512);
            int cap = exeSb.Capacity;
            if (QueryFullProcessImageName(hProc, 0u, exeSb, ref cap) && cap > 0)
            {
                procName = Path.GetFileNameWithoutExtension(exeSb.ToString(0, cap));
            }
            return QueryProcessElevated(hProc, true);
        }

        private static string FormatHwnd(IntPtr hwnd)
        {
            return string.Format("0x{0:X}", hwnd.ToInt64());
        }

        public static IntPtr ParseHwnd(string text)
        {
            if (string.IsNullOrEmpty(text)) return IntPtr.Zero;
            string clean = text.Trim();
            if (clean.StartsWith("local:window:", StringComparison.OrdinalIgnoreCase))
            {
                clean = clean.Substring("local:window:".Length).Trim();
            }
            long val = 0;
            if (clean.StartsWith("0x", StringComparison.OrdinalIgnoreCase))
            {
                if (long.TryParse(clean.Substring(2), System.Globalization.NumberStyles.HexNumber, null, out val))
                {
                    return new IntPtr(val);
                }
            }
            if (long.TryParse(clean, out val))
            {
                return new IntPtr(val);
            }
            return IntPtr.Zero;
        }

        private static string ReadWindowTitle(IntPtr hwnd)
        {
            int len = GetWindowTextLength(hwnd);
            if (len <= 0) return "";
            StringBuilder sb = new StringBuilder(len + 2);
            GetWindowText(hwnd, sb, sb.Capacity);
            return sb.ToString();
        }

        private static string ReadWindowClass(IntPtr hwnd)
        {
            StringBuilder sb = new StringBuilder(256);
            GetClassName(hwnd, sb, sb.Capacity);
            return sb.ToString();
        }

        public static Dictionary<string, object> GetVirtualScreenInfo()
        {
            EnsureInitialized();
            Dictionary<string, object> vs = new Dictionary<string, object>();
            vs["x"] = GetSystemMetrics(SM_XVIRTUALSCREEN);
            vs["y"] = GetSystemMetrics(SM_YVIRTUALSCREEN);
            vs["width"] = Math.Max(1, GetSystemMetrics(SM_CXVIRTUALSCREEN));
            vs["height"] = Math.Max(1, GetSystemMetrics(SM_CYVIRTUALSCREEN));
            return vs;
        }

        public static Dictionary<string, object> GetCursorPosition()
        {
            EnsureInitialized();
            POINT pt;
            if (!GetCursorPos(out pt))
            {
                pt.X = 0;
                pt.Y = 0;
            }
            Dictionary<string, object> res = new Dictionary<string, object>();
            res["x"] = pt.X;
            res["y"] = pt.Y;
            return res;
        }

        public static Dictionary<string, object> ListMonitors()
        {
            EnsureInitialized();
            List<Dictionary<string, object>> rawList = new List<Dictionary<string, object>>();

            MonitorEnumProc callback = delegate(IntPtr hMon, IntPtr hdc, ref RECT lprc, IntPtr data)
            {
                MONITORINFOEX mi = new MONITORINFOEX();
                mi.cbSize = Marshal.SizeOf(typeof(MONITORINFOEX));
                if (!GetMonitorInfo(hMon, ref mi)) return true;

                uint dpiX = 96;
                uint dpiY = 96;
                try { GetDpiForMonitor(hMon, 0, out dpiX, out dpiY); } catch { }
                if (dpiX == 0) dpiX = 96;
                if (dpiY == 0) dpiY = 96;

                int x = mi.rcMonitor.Left;
                int y = mi.rcMonitor.Top;
                int w = Math.Max(1, mi.rcMonitor.Right - mi.rcMonitor.Left);
                int h = Math.Max(1, mi.rcMonitor.Bottom - mi.rcMonitor.Top);
                bool isPrimary = (mi.dwFlags & 1u) != 0;

                Dictionary<string, object> bounds = new Dictionary<string, object>();
                bounds["x"] = x;
                bounds["y"] = y;
                bounds["width"] = w;
                bounds["height"] = h;

                Dictionary<string, object> work = new Dictionary<string, object>();
                work["x"] = mi.rcWork.Left;
                work["y"] = mi.rcWork.Top;
                work["width"] = Math.Max(1, mi.rcWork.Right - mi.rcWork.Left);
                work["height"] = Math.Max(1, mi.rcWork.Bottom - mi.rcWork.Top);

                Dictionary<string, object> item = new Dictionary<string, object>();
                item["deviceName"] = mi.szDevice != null ? mi.szDevice.TrimEnd('\0') : "";
                item["primary"] = isPrimary;
                item["bounds"] = bounds;
                item["workArea"] = work;
                item["dpiX"] = (int)dpiX;
                item["dpiY"] = (int)dpiY;
                item["scaleFactor"] = Math.Round((double)dpiX / 96.0, 2);
                rawList.Add(item);
                return true;
            };

            EnumDisplayMonitors(IntPtr.Zero, IntPtr.Zero, callback, IntPtr.Zero);

            rawList.Sort(delegate(Dictionary<string, object> a, Dictionary<string, object> b)
            {
                bool pa = (bool)a["primary"];
                bool pb = (bool)b["primary"];
                if (pa != pb) return pa ? -1 : 1;
                Dictionary<string, object> ba = (Dictionary<string, object>)a["bounds"];
                Dictionary<string, object> bb = (Dictionary<string, object>)b["bounds"];
                int cx = ((int)ba["x"]).CompareTo((int)bb["x"]);
                if (cx != 0) return cx;
                return ((int)ba["y"]).CompareTo((int)bb["y"]);
            });

            for (int i = 0; i < rawList.Count; i++)
            {
                rawList[i]["index"] = i;
                rawList[i]["id"] = string.Format("local:monitor-{0}", i);
            }

            Dictionary<string, object> output = new Dictionary<string, object>();
            output["monitors"] = rawList;
            output["virtualScreen"] = GetVirtualScreenInfo();
            output["cursor"] = GetCursorPosition();
            output["selfElevated"] = _selfElevated;
            return output;
        }

        public static Dictionary<string, object> GetWindowSummary(IntPtr hwnd)
        {
            if (hwnd == IntPtr.Zero || !IsWindow(hwnd)) return null;
            RECT rc;
            if (!GetWindowRect(hwnd, out rc)) return null;

            uint pid = 0;
            string procName = "";
            bool elevated = IsHwndElevated(hwnd, out pid, out procName);

            uint dpi = 96;
            try { dpi = GetDpiForWindow(hwnd); } catch { }
            if (dpi == 0) dpi = 96;

            Dictionary<string, object> bounds = new Dictionary<string, object>();
            bounds["x"] = rc.Left;
            bounds["y"] = rc.Top;
            bounds["width"] = Math.Max(0, rc.Right - rc.Left);
            bounds["height"] = Math.Max(0, rc.Bottom - rc.Top);

            Dictionary<string, object> win = new Dictionary<string, object>();
            win["hwnd"] = FormatHwnd(hwnd);
            win["windowId"] = FormatHwnd(hwnd);
            win["title"] = ReadWindowTitle(hwnd);
            win["className"] = ReadWindowClass(hwnd);
            win["processId"] = (int)pid;
            win["processName"] = procName;
            win["bounds"] = bounds;
            win["dpi"] = (int)dpi;
            win["scaleFactor"] = Math.Round((double)dpi / 96.0, 2);
            win["isMinimized"] = IsIconic(hwnd);
            win["isMaximized"] = IsZoomed(hwnd);
            win["isForeground"] = (hwnd == GetForegroundWindow());
            win["isElevated"] = elevated;
            return win;
        }

        public static List<Dictionary<string, object>> ListWindows(string query)
        {
            EnsureInitialized();
            IntPtr fg = GetForegroundWindow();
            string q = query != null ? query.Trim().ToLowerInvariant() : "";
            List<Dictionary<string, object>> list = new List<Dictionary<string, object>>();

            EnumWindowsProc cb = delegate(IntPtr hWnd, IntPtr lParam)
            {
                if (!IsWindowVisible(hWnd)) return true;
                int cloaked = 0;
                try
                {
                    if (DwmGetWindowAttribute(hWnd, DWMWA_CLOAKED, out cloaked, sizeof(int)) == 0 && cloaked != 0)
                    {
                        return true;
                    }
                }
                catch { }

                string title = ReadWindowTitle(hWnd);
                if (string.IsNullOrWhiteSpace(title)) return true;
                string cls = ReadWindowClass(hWnd);
                if (cls == "Progman" || cls == "WorkerW") return true;

                RECT rc;
                if (!GetWindowRect(hWnd, out rc)) return true;
                int w = rc.Right - rc.Left;
                int h = rc.Bottom - rc.Top;
                if (!IsIconic(hWnd) && (w < 16 || h < 16)) return true;

                Dictionary<string, object> info = GetWindowSummary(hWnd);
                if (info == null) return true;
                info["isForeground"] = (hWnd == fg);

                if (q.Length > 0)
                {
                    string tLow = ((string)info["title"]).ToLowerInvariant();
                    string pLow = ((string)info["processName"]).ToLowerInvariant();
                    if (!tLow.Contains(q) && !pLow.Contains(q)) return true;
                }

                list.Add(info);
                return list.Count < 160;
            };

            EnumWindows(cb, IntPtr.Zero);
            return list;
        }

        private static bool IsSecondaryItemRole(string role)
        {
            return role == "ListItem" || role == "TreeItem" || role == "DataItem";
        }

        private static bool HasNearbyDuplicate(List<Dictionary<string, object>> list, int cx, int cy, string role, int minDistPx)
        {
            for (int i = 0; i < list.Count; i++)
            {
                Dictionary<string, object> existing = list[i];
                if (!existing.ContainsKey("_cx") || !existing.ContainsKey("_cy")) continue;
                int ex = (int)existing["_cx"];
                int ey = (int)existing["_cy"];
                if (Math.Abs(ex - cx) <= minDistPx && Math.Abs(ey - cy) <= minDistPx)
                {
                    string existingRole = existing.ContainsKey("role") ? (string)existing["role"] : "";
                    if (existingRole == role || (IsSecondaryItemRole(role) && IsSecondaryItemRole(existingRole)))
                    {
                        return true;
                    }
                }
            }
            return false;
        }

        public class AccessibilityQueryResult
        {
            public List<Dictionary<string, object>> Items = new List<Dictionary<string, object>>();
            public bool Truncated = false;
            public int TotalCandidates = 0;
            public string Status = "ok";
            public string Error = null;
            public string ScopedHwnd = null;
        }

        private static void CollectInteractiveNodesFromHwnd(IntPtr hwnd, Condition cond, int originX, int originY, int targetW, int targetH, int viewX, int viewY, int viewW, int viewH, int maxItems, bool checkOcclusion, AccessibilityQueryResult result)
        {
            if (hwnd == IntPtr.Zero || !IsWindow(hwnd) || maxItems <= 0) return;
            result.ScopedHwnd = FormatHwnd(hwnd);
            AutomationElement root = AutomationElement.FromHandle(hwnd);
            if (root == null) return;
            AutomationElementCollection found = root.FindAll(TreeScope.Descendants, cond);
            if (found == null) return;

            RECT primaryRect;
            bool hasPrimaryRect = GetWindowRect(hwnd, out primaryRect);

            int viewRight = viewX + Math.Max(1, viewW);
            int viewBottom = viewY + Math.Max(1, viewH);

            List<Dictionary<string, object>> primaryControls = new List<Dictionary<string, object>>();
            List<Dictionary<string, object>> secondaryItems = new List<Dictionary<string, object>>();

            int count = found.Count;
            int scanCap = Math.Min(count, Math.Max(maxItems * 8, 512));
            bool hitScanCap = count > scanCap;
            for (int i = 0; i < scanCap; i++)
            {
                try
                {
                    AutomationElement el = found[i];
                    AutomationElement.AutomationElementInformation cur = el.Current;
                    if (cur.IsOffscreen || !cur.IsEnabled) continue;
                    System.Windows.Rect r = cur.BoundingRectangle;
                    if (r.IsEmpty || double.IsInfinity(r.Width) || double.IsInfinity(r.Height) || r.Width < 3 || r.Height < 3) continue;

                    int relX = (int)Math.Round(r.Left) - originX;
                    int relY = (int)Math.Round(r.Top) - originY;
                    int rw = (int)Math.Round(r.Width);
                    int rh = (int)Math.Round(r.Height);

                    // Filter to the actual captured view rectangle (full target or zoom crop) before capping and numbering.
                    if (relX + rw <= viewX || relY + rh <= viewY || relX >= viewRight || relY >= viewBottom) continue;

                    int cx = Math.Max(0, Math.Min(targetW - 1, relX + rw / 2));
                    int cy = Math.Max(0, Math.Min(targetH - 1, relY + rh / 2));
                    int screenCx = originX + cx;
                    int screenCy = originY + cy;

                    if (hasPrimaryRect)
                    {
                        if (screenCx < primaryRect.Left - 4 || screenCx > primaryRect.Right + 4 ||
                            screenCy < primaryRect.Top - 4 || screenCy > primaryRect.Bottom + 4)
                        {
                            continue;
                        }
                    }

                    if (checkOcclusion)
                    {
                        POINT pt;
                        pt.X = screenCx;
                        pt.Y = screenCy;
                        IntPtr hit = WindowFromPoint(pt);
                        if (hit != IntPtr.Zero)
                        {
                            IntPtr hitRoot = GetAncestor(hit, GA_ROOT);
                            if (hitRoot == IntPtr.Zero) hitRoot = hit;
                            if (hitRoot != hwnd)
                            {
                                // Another top-level window (even in the same process) covers this point.
                                continue;
                            }
                        }
                    }

                    string role = cur.ControlType != null ? cur.ControlType.ProgrammaticName : "ControlType.Custom";
                    if (role.StartsWith("ControlType.", StringComparison.Ordinal))
                    {
                        role = role.Substring("ControlType.".Length);
                    }

                    bool isSecondary = IsSecondaryItemRole(role);
                    List<Dictionary<string, object>> bucket = isSecondary ? secondaryItems : primaryControls;
                    int minDist = isSecondary ? 10 : 6;
                    if (HasNearbyDuplicate(bucket, cx, cy, role, minDist)) continue;
                    if (isSecondary && HasNearbyDuplicate(primaryControls, cx, cy, role, 6)) continue;

                    int normX = targetW <= 1 ? 0 : (int)Math.Round((cx * 1000.0) / (targetW - 1));
                    int normY = targetH <= 1 ? 0 : (int)Math.Round((cy * 1000.0) / (targetH - 1));

                    Dictionary<string, object> b = new Dictionary<string, object>();
                    b["x"] = relX;
                    b["y"] = relY;
                    b["width"] = rw;
                    b["height"] = rh;

                    Dictionary<string, object> centerNorm = new Dictionary<string, object>();
                    centerNorm["x"] = normX;
                    centerNorm["y"] = normY;

                    string name = cur.Name != null ? cur.Name : "";
                    Dictionary<string, object> node = new Dictionary<string, object>();
                    node["role"] = role;
                    node["name"] = name;
                    node["label"] = name;
                    node["automationId"] = cur.AutomationId != null ? cur.AutomationId : "";
                    node["bounds"] = b;
                    node["centerNorm1000"] = centerNorm;
                    node["ownerHwnd"] = FormatHwnd(hwnd);
                    node["_cx"] = cx;
                    node["_cy"] = cy;
                    bucket.Add(node);
                }
                catch { }
            }

            int totalCollected = primaryControls.Count + secondaryItems.Count;
            result.TotalCandidates = totalCollected;
            result.Truncated = hitScanCap || (totalCollected > maxItems);

            for (int i = 0; i < primaryControls.Count && result.Items.Count < maxItems; i++)
            {
                Dictionary<string, object> node = primaryControls[i];
                node.Remove("_cx");
                node.Remove("_cy");
                node["somId"] = result.Items.Count + 1;
                result.Items.Add(node);
            }
            for (int i = 0; i < secondaryItems.Count && result.Items.Count < maxItems; i++)
            {
                Dictionary<string, object> node = secondaryItems[i];
                node.Remove("_cx");
                node.Remove("_cy");
                node["somId"] = result.Items.Count + 1;
                result.Items.Add(node);
            }
        }

        private static AccessibilityQueryResult QueryAccessibilityCore(IntPtr targetHwnd, int originX, int originY, int targetW, int targetH, int viewX, int viewY, int viewW, int viewH, int maxNodes)
        {
            AccessibilityQueryResult result = new AccessibilityQueryResult();
            Condition interactiveCond = new OrCondition(
                new PropertyCondition(AutomationElement.ControlTypeProperty, ControlType.Button),
                new PropertyCondition(AutomationElement.ControlTypeProperty, ControlType.Edit),
                new PropertyCondition(AutomationElement.ControlTypeProperty, ControlType.Document),
                new PropertyCondition(AutomationElement.ControlTypeProperty, ControlType.CheckBox),
                new PropertyCondition(AutomationElement.ControlTypeProperty, ControlType.ComboBox),
                new PropertyCondition(AutomationElement.ControlTypeProperty, ControlType.MenuItem),
                new PropertyCondition(AutomationElement.ControlTypeProperty, ControlType.TabItem),
                new PropertyCondition(AutomationElement.ControlTypeProperty, ControlType.Hyperlink),
                new PropertyCondition(AutomationElement.ControlTypeProperty, ControlType.ListItem),
                new PropertyCondition(AutomationElement.ControlTypeProperty, ControlType.RadioButton),
                new PropertyCondition(AutomationElement.ControlTypeProperty, ControlType.Slider),
                new PropertyCondition(AutomationElement.ControlTypeProperty, ControlType.TreeItem),
                new PropertyCondition(AutomationElement.ControlTypeProperty, ControlType.DataItem)
            );

            int maxItems = maxNodes > 0 ? maxNodes : 64;
            IntPtr primaryHwnd = targetHwnd != IntPtr.Zero ? targetHwnd : GetForegroundWindow();
            bool checkOcclusion = (targetHwnd == IntPtr.Zero);
            CollectInteractiveNodesFromHwnd(primaryHwnd, interactiveCond, originX, originY, targetW, targetH, viewX, viewY, viewW, viewH, maxItems, checkOcclusion, result);
            return result;
        }

        public static AccessibilityQueryResult QueryAccessibilityBounded(IntPtr targetHwnd, int originX, int originY, int targetW, int targetH, int timeoutMs, int maxNodes, int viewX = 0, int viewY = 0, int viewW = 0, int viewH = 0)
        {
            int limitMs = timeoutMs > 0 ? timeoutMs : 1500;
            int effViewW = viewW > 0 ? viewW : targetW;
            int effViewH = viewH > 0 ? viewH : targetH;
            try
            {
                Task<AccessibilityQueryResult> task = Task<AccessibilityQueryResult>.Factory.StartNew(
                    delegate() { return QueryAccessibilityCore(targetHwnd, originX, originY, targetW, targetH, viewX, viewY, effViewW, effViewH, maxNodes); }
                );
                if (task.Wait(limitMs))
                {
                    return task.Result;
                }
                AccessibilityQueryResult timedOut = new AccessibilityQueryResult();
                timedOut.Status = "timeout";
                timedOut.Truncated = true;
                timedOut.Error = "UI Automation query timed out after " + limitMs + "ms.";
                timedOut.ScopedHwnd = targetHwnd != IntPtr.Zero ? FormatHwnd(targetHwnd) : FormatHwnd(GetForegroundWindow());
                return timedOut;
            }
            catch (Exception ex)
            {
                AccessibilityQueryResult failed = new AccessibilityQueryResult();
                failed.Status = "error";
                failed.Error = ex.InnerException != null ? ex.InnerException.Message : ex.Message;
                failed.ScopedHwnd = targetHwnd != IntPtr.Zero ? FormatHwnd(targetHwnd) : FormatHwnd(GetForegroundWindow());
                return failed;
            }
        }

        private static void DrawGridOverlay(Graphics g, int width, int height)
        {
            g.SmoothingMode = SmoothingMode.AntiAlias;
            Font font = _overlayFont != null ? _overlayFont : SystemFonts.DefaultFont;
            using (Pen minorPen = new Pen(Color.FromArgb(95, 44, 94, 79), 1f))
            using (Pen majorPen = new Pen(Color.FromArgb(155, 44, 94, 79), 1.3f))
            using (SolidBrush pillBg = new SolidBrush(Color.FromArgb(205, 24, 24, 22)))
            using (SolidBrush pillFg = new SolidBrush(Color.FromArgb(255, 246, 244, 239)))
            {
                for (int step = 100; step <= 900; step += 100)
                {
                    float gx = (float)((step / 1000.0) * Math.Max(1, width - 1));
                    float gy = (float)((step / 1000.0) * Math.Max(1, height - 1));
                    Pen p = (step == 500) ? majorPen : minorPen;
                    g.DrawLine(p, gx, 0, gx, height);
                    g.DrawLine(p, 0, gy, width, gy);

                    string label = step.ToString();
                    SizeF sz = g.MeasureString(label, font);
                    float tx = Math.Min(width - sz.Width - 4f, gx + 2f);
                    g.FillRectangle(pillBg, tx, 2f, sz.Width + 2f, sz.Height);
                    g.DrawString(label, font, pillFg, tx + 1f, 2f);

                    float ty = Math.Min(height - sz.Height - 2f, gy + 2f);
                    g.FillRectangle(pillBg, 2f, ty, sz.Width + 2f, sz.Height);
                    g.DrawString(label, font, pillFg, 3f, ty);
                }
            }
        }

        private static bool BadgeOverlapsAny(RectangleF candidate, List<RectangleF> placed)
        {
            for (int i = 0; i < placed.Count; i++)
            {
                if (placed[i].IntersectsWith(candidate)) return true;
            }
            return false;
        }

        private static void DrawSomOverlay(Graphics g, int outW, int outH, int viewX, int viewY, int viewW, int viewH, List<Dictionary<string, object>> nodes)
        {
            if (nodes == null || nodes.Count == 0) return;
            g.SmoothingMode = SmoothingMode.AntiAlias;
            Font font = _overlayFont != null ? _overlayFont : SystemFonts.DefaultFont;
            List<RectangleF> placedBadges = new List<RectangleF>();
            using (Pen boxPen = new Pen(Color.FromArgb(210, 44, 94, 79), 1.5f))
            using (SolidBrush badgeBg = new SolidBrush(Color.FromArgb(230, 184, 93, 25)))
            using (SolidBrush badgeFg = new SolidBrush(Color.FromArgb(255, 252, 251, 248)))
            {
                double scaleX = (double)outW / Math.Max(1, viewW);
                double scaleY = (double)outH / Math.Max(1, viewH);

                for (int i = 0; i < nodes.Count; i++)
                {
                    Dictionary<string, object> n = nodes[i];
                    Dictionary<string, object> b = (Dictionary<string, object>)n["bounds"];
                    int bx = (int)b["x"] - viewX;
                    int by = (int)b["y"] - viewY;
                    int bw = (int)b["width"];
                    int bh = (int)b["height"];
                    if (bx + bw <= 0 || by + bh <= 0 || bx >= viewW || by >= viewH) continue;

                    float rx = (float)(bx * scaleX);
                    float ry = (float)(by * scaleY);
                    float rw = Math.Max(4f, (float)(bw * scaleX));
                    float rh = Math.Max(4f, (float)(bh * scaleY));
                    g.DrawRectangle(boxPen, rx, ry, rw, rh);

                    string tag = string.Format("[{0}]", n["somId"]);
                    SizeF sz = g.MeasureString(tag, font);
                    float badgeW = sz.Width + 2f;
                    float badgeH = sz.Height;

                    RectangleF[] candidates = new RectangleF[]
                    {
                        new RectangleF(Math.Max(0f, Math.Min(outW - badgeW, rx)), Math.Max(0f, ry - badgeH >= 0 ? ry - badgeH : ry), badgeW, badgeH),
                        new RectangleF(Math.Max(0f, Math.Min(outW - badgeW, rx + rw - badgeW)), Math.Max(0f, Math.Min(outH - badgeH, ry)), badgeW, badgeH),
                        new RectangleF(Math.Max(0f, Math.Min(outW - badgeW, rx)), Math.Max(0f, Math.Min(outH - badgeH, ry + rh - badgeH)), badgeW, badgeH),
                        new RectangleF(Math.Max(0f, Math.Min(outW - badgeW, rx + rw - badgeW)), Math.Max(0f, Math.Min(outH - badgeH, ry + rh - badgeH)), badgeW, badgeH)
                    };

                    RectangleF chosen = candidates[0];
                    for (int c = 0; c < candidates.Length; c++)
                    {
                        if (!BadgeOverlapsAny(candidates[c], placedBadges))
                        {
                            chosen = candidates[c];
                            break;
                        }
                    }
                    placedBadges.Add(chosen);
                    g.FillRectangle(badgeBg, chosen.X, chosen.Y, chosen.Width, chosen.Height);
                    g.DrawString(tag, font, badgeFg, chosen.X + 1f, chosen.Y);
                }
            }
        }

        private static Bitmap EnsureReusableBitmap(ref Bitmap slot, int w, int h, PixelFormat fmt)
        {
            if (slot != null && slot.Width == w && slot.Height == h && slot.PixelFormat == fmt)
            {
                return slot;
            }
            if (slot != null)
            {
                slot.Dispose();
                slot = null;
            }
            slot = new Bitmap(w, h, fmt);
            return slot;
        }

        private static ImageCodecInfo GetJpegCodec()
        {
            if (!_jpegCodecResolved)
            {
                _jpegCodecResolved = true;
                try
                {
                    ImageCodecInfo[] codecs = ImageCodecInfo.GetImageEncoders();
                    for (int i = 0; i < codecs.Length; i++)
                    {
                        if (string.Equals(codecs[i].MimeType, "image/jpeg", StringComparison.OrdinalIgnoreCase))
                        {
                            _jpegCodec = codecs[i];
                            break;
                        }
                    }
                }
                catch { }
            }
            return _jpegCodec;
        }

        private static string ComputeSampledPixelHash(Bitmap bmp)
        {
            if (bmp == null) return "";
            int w = bmp.Width;
            int h = bmp.Height;
            if (w <= 0 || h <= 0) return "";
            BitmapData data = null;
            try
            {
                data = bmp.LockBits(new Rectangle(0, 0, w, h), ImageLockMode.ReadOnly, PixelFormat.Format24bppRgb);
                int stride = Math.Abs(data.Stride);
                int totalBytes = stride * h;
                if (totalBytes <= 0) return "";
                byte[] rowBuf = new byte[stride];
                int stepY = Math.Max(1, h / 48);
                int stepX = Math.Max(1, w / 64);
                ulong hash = 14695981039346656037UL;
                hash ^= (ulong)w; hash *= 1099511628211UL;
                hash ^= (ulong)h; hash *= 1099511628211UL;
                IntPtr scan0 = data.Scan0;
                int rowStride = data.Stride;
                for (int y = 0; y < h; y += stepY)
                {
                    IntPtr rowPtr = new IntPtr(scan0.ToInt64() + (long)y * rowStride);
                    Marshal.Copy(rowPtr, rowBuf, 0, stride);
                    for (int x = 0; x < w; x += stepX)
                    {
                        int off = x * 3;
                        if (off + 2 < stride)
                        {
                            hash ^= rowBuf[off]; hash *= 1099511628211UL;
                            hash ^= rowBuf[off + 1]; hash *= 1099511628211UL;
                            hash ^= rowBuf[off + 2]; hash *= 1099511628211UL;
                        }
                    }
                }
                return string.Format("{0:x16}", hash);
            }
            catch
            {
                return "";
            }
            finally
            {
                if (data != null)
                {
                    try { bmp.UnlockBits(data); } catch { }
                }
            }
        }

        public static Dictionary<string, object> CaptureRegion(
            string hwndStr,
            int originX,
            int originY,
            int targetW,
            int targetH,
            bool hasCrop,
            int cropX,
            int cropY,
            int cropW,
            int cropH,
            int maxWidth,
            int maxHeight,
            string overlay,
            bool includeAccessibility,
            string format = "png",
            int quality = 80,
            int maxAccessibilityNodes = 64)
        {
            EnsureInitialized();
            IntPtr targetHwnd = ParseHwnd(hwndStr);
            if (targetHwnd != IntPtr.Zero)
            {
                if (!IsWindow(targetHwnd)) throw new ArgumentException("Window no longer exists: " + hwndStr);
                RECT wr;
                if (GetWindowRect(targetHwnd, out wr))
                {
                    originX = wr.Left;
                    originY = wr.Top;
                    targetW = Math.Max(1, wr.Right - wr.Left);
                    targetH = Math.Max(1, wr.Bottom - wr.Top);
                }
            }

            int viewX = hasCrop ? Math.Max(0, Math.Min(targetW - 1, cropX)) : 0;
            int viewY = hasCrop ? Math.Max(0, Math.Min(targetH - 1, cropY)) : 0;
            int viewW = hasCrop ? Math.Max(1, Math.Min(targetW - viewX, cropW)) : targetW;
            int viewH = hasCrop ? Math.Max(1, Math.Min(targetH - viewY, cropH)) : targetH;

            Bitmap ownedWindowCrop = null;
            Bitmap croppedNative = null;
            Bitmap finalBmp = null;

            try
            {
                int mw = maxWidth > 0 ? maxWidth : viewW;
                int mh = maxHeight > 0 ? maxHeight : viewH;
                double scale = Math.Min(1.0, Math.Min((double)mw / viewW, (double)mh / viewH));
                int outW = scale < 1.0 ? Math.Max(1, (int)Math.Round(viewW * scale)) : viewW;
                int outH = scale < 1.0 ? Math.Max(1, (int)Math.Round(viewH * scale)) : viewH;

                int preW = viewW;
                int preH = viewH;

                if (targetHwnd != IntPtr.Zero)
                {
                    Bitmap fullWin = EnsureReusableBitmap(ref _reuseSrcBmp, targetW, targetH, PixelFormat.Format32bppPArgb);
                    bool printed = false;
                    using (Graphics gw = Graphics.FromImage(fullWin))
                    {
                        IntPtr hdc = gw.GetHdc();
                        try
                        {
                            printed = PrintWindow(targetHwnd, hdc, 2u);
                        }
                        finally
                        {
                            gw.ReleaseHdc(hdc);
                        }
                        if (!printed)
                        {
                            gw.CopyFromScreen(originX, originY, 0, 0, new Size(targetW, targetH), CopyPixelOperation.SourceCopy);
                        }
                    }
                    if (hasCrop)
                    {
                        ownedWindowCrop = fullWin.Clone(new Rectangle(viewX, viewY, viewW, viewH), PixelFormat.Format32bppPArgb);
                        croppedNative = ownedWindowCrop;
                    }
                    else
                    {
                        croppedNative = fullWin;
                    }
                }
                else if (viewW >= (int)(outW * 1.5) && viewH >= (int)(outH * 1.5))
                {
                    preW = Math.Min(viewW, Math.Max(outW, (int)Math.Round(outW * 1.35)));
                    preH = Math.Min(viewH, Math.Max(outH, (int)Math.Round(outH * 1.35)));
                    croppedNative = EnsureReusableBitmap(ref _reuseSrcBmp, preW, preH, PixelFormat.Format32bppPArgb);
                    using (Graphics gs = Graphics.FromImage(croppedNative))
                    {
                        IntPtr dstHdc = gs.GetHdc();
                        IntPtr scrHdc = GetDC(IntPtr.Zero);
                        try
                        {
                            SetStretchBltMode(dstHdc, 4);
                            SetBrushOrgEx(dstHdc, 0, 0, IntPtr.Zero);
                            StretchBlt(dstHdc, 0, 0, preW, preH, scrHdc, originX + viewX, originY + viewY, viewW, viewH, 0x00CC0020u);
                        }
                        finally
                        {
                            if (scrHdc != IntPtr.Zero) ReleaseDC(IntPtr.Zero, scrHdc);
                            gs.ReleaseHdc(dstHdc);
                        }
                    }
                }
                else
                {
                    croppedNative = EnsureReusableBitmap(ref _reuseSrcBmp, viewW, viewH, PixelFormat.Format32bppPArgb);
                    using (Graphics gs = Graphics.FromImage(croppedNative))
                    {
                        gs.CopyFromScreen(originX + viewX, originY + viewY, 0, 0, new Size(viewW, viewH), CopyPixelOperation.SourceCopy);
                    }
                }

                bool wantJpeg = (string.Equals(format, "jpeg", StringComparison.OrdinalIgnoreCase)
                    || string.Equals(format, "jpg", StringComparison.OrdinalIgnoreCase))
                    && GetJpegCodec() != null;

                if (outW != preW || outH != preH)
                {
                    finalBmp = EnsureReusableBitmap(ref _reuseOutBmp, outW, outH, PixelFormat.Format24bppRgb);
                    using (Graphics gd = Graphics.FromImage(finalBmp))
                    {
                        gd.CompositingMode = CompositingMode.SourceCopy;
                        if (wantJpeg)
                        {
                            gd.InterpolationMode = InterpolationMode.Bilinear;
                            gd.PixelOffsetMode = PixelOffsetMode.Half;
                            gd.SmoothingMode = SmoothingMode.HighSpeed;
                            gd.CompositingQuality = CompositingQuality.HighSpeed;
                        }
                        else
                        {
                            gd.InterpolationMode = InterpolationMode.HighQualityBicubic;
                            gd.PixelOffsetMode = PixelOffsetMode.HighQuality;
                            gd.SmoothingMode = SmoothingMode.HighQuality;
                            gd.CompositingQuality = CompositingQuality.HighQuality;
                        }
                        gd.DrawImage(croppedNative, new Rectangle(0, 0, outW, outH), new Rectangle(0, 0, preW, preH), GraphicsUnit.Pixel);
                    }
                }
                else
                {
                    finalBmp = EnsureReusableBitmap(ref _reuseOutBmp, outW, outH, PixelFormat.Format24bppRgb);
                    using (Graphics gd = Graphics.FromImage(finalBmp))
                    {
                        gd.CompositingMode = CompositingMode.SourceCopy;
                        gd.DrawImage(croppedNative, 0, 0, outW, outH);
                    }
                }

                bool needAx = includeAccessibility || string.Equals(overlay, "som", StringComparison.OrdinalIgnoreCase);
                AccessibilityQueryResult axResult = needAx
                    ? QueryAccessibilityBounded(targetHwnd, originX, originY, targetW, targetH, 1500, maxAccessibilityNodes, viewX, viewY, viewW, viewH)
                    : new AccessibilityQueryResult();
                List<Dictionary<string, object>> axNodes = axResult.Items;
                bool somDrawn = false;

                if (string.Equals(overlay, "grid", StringComparison.OrdinalIgnoreCase))
                {
                    using (Graphics go = Graphics.FromImage(finalBmp))
                    {
                        DrawGridOverlay(go, outW, outH);
                    }
                }
                else if (string.Equals(overlay, "som", StringComparison.OrdinalIgnoreCase))
                {
                    using (Graphics go = Graphics.FromImage(finalBmp))
                    {
                        DrawSomOverlay(go, outW, outH, viewX, viewY, viewW, viewH, axNodes);
                    }
                    somDrawn = true;
                }

                string pixelHash = ComputeSampledPixelHash(finalBmp);
                string mimeType = "image/png";
                _reusePngStream.Position = 0;
                _reusePngStream.SetLength(0);
                if (wantJpeg)
                {
                    int clampedQ = Math.Max(30, Math.Min(95, quality > 0 ? quality : 80));
                    using (EncoderParameters encParams = new EncoderParameters(1))
                    {
                        encParams.Param[0] = new EncoderParameter(System.Drawing.Imaging.Encoder.Quality, (long)clampedQ);
                        finalBmp.Save(_reusePngStream, GetJpegCodec(), encParams);
                    }
                    mimeType = "image/jpeg";
                }
                else
                {
                    finalBmp.Save(_reusePngStream, ImageFormat.Png);
                }
                int byteLen = (int)_reusePngStream.Length;
                string b64 = Convert.ToBase64String(_reusePngStream.GetBuffer(), 0, byteLen);

                Dictionary<string, object> imgSize = new Dictionary<string, object>();
                imgSize["width"] = outW;
                imgSize["height"] = outH;

                Dictionary<string, object> logSize = new Dictionary<string, object>();
                logSize["width"] = targetW;
                logSize["height"] = targetH;

                Dictionary<string, object> originObj = new Dictionary<string, object>();
                originObj["x"] = originX;
                originObj["y"] = originY;

                Dictionary<string, object> cropObj = null;
                if (hasCrop)
                {
                    cropObj = new Dictionary<string, object>();
                    cropObj["x"] = viewX;
                    cropObj["y"] = viewY;
                    cropObj["width"] = viewW;
                    cropObj["height"] = viewH;
                }

                IntPtr fg = GetForegroundWindow();
                Dictionary<string, object> res = new Dictionary<string, object>();
                res["mimeType"] = mimeType;
                res["pixelHash"] = pixelHash;
                res["imageBase64"] = b64;
                res["byteLength"] = byteLen;
                res["imageSize"] = imgSize;
                res["logicalSize"] = logSize;
                res["targetOrigin"] = originObj;
                res["cropBounds"] = cropObj;
                res["cursor"] = GetCursorPosition();
                res["foregroundWindow"] = GetWindowSummary(fg);
                res["accessibility"] = axNodes;
                res["somDrawn"] = somDrawn;
                res["accessibilityTruncated"] = axResult.Truncated;
                res["accessibilityStatus"] = axResult.Status;
                res["accessibilityTotalCandidates"] = axResult.TotalCandidates;
                if (axResult.ScopedHwnd != null) res["accessibilityScopedHwnd"] = axResult.ScopedHwnd;
                if (axResult.Error != null) res["accessibilityError"] = axResult.Error;
                return res;
            }
            finally
            {
                if (ownedWindowCrop != null) ownedWindowCrop.Dispose();
            }
        }

        private static int DictInt(Dictionary<string, object> d, string k, int fallback)
        {
            if (d != null && d.ContainsKey(k) && d[k] != null) return Convert.ToInt32(d[k]);
            return fallback;
        }

        private static bool DictBool(Dictionary<string, object> d, string k, bool fallback)
        {
            if (d != null && d.ContainsKey(k) && d[k] != null) return Convert.ToBoolean(d[k]);
            return fallback;
        }

        private static string DictStr(Dictionary<string, object> d, string k, string fallback)
        {
            if (d != null && d.ContainsKey(k) && d[k] != null) return Convert.ToString(d[k]);
            return fallback;
        }

        public static string BuildReadyLine(int pid)
        {
            EnsureInitialized();
            Dictionary<string, object> msg = new Dictionary<string, object>();
            msg["jsonrpc"] = "2.0";
            msg["method"] = "ready";
            msg["pid"] = pid;
            return SerializeJson(msg);
        }

        public static string HandleRpcLine(string line, int pid, out bool shouldExit)
        {
            shouldExit = false;
            object reqId = null;
            try
            {
                Dictionary<string, object> msg = DeserializeJson(line);
                if (msg != null && msg.ContainsKey("id")) reqId = msg["id"];
                string method = DictStr(msg, "method", "");
                Dictionary<string, object> p = null;
                if (msg != null && msg.ContainsKey("params") && msg["params"] is Dictionary<string, object>)
                {
                    p = (Dictionary<string, object>)msg["params"];
                }

                object result = null;
                switch (method)
                {
                    case "ping":
                    {
                        Dictionary<string, object> d = new Dictionary<string, object>();
                        d["ok"] = true;
                        d["pid"] = pid;
                        result = d;
                        break;
                    }
                    case "listMonitors":
                        result = ListMonitors();
                        break;
                    case "getCursorPos":
                        result = GetCursorPosition();
                        break;
                    case "listWindows":
                    {
                        Dictionary<string, object> d = new Dictionary<string, object>();
                        d["windows"] = ListWindows(DictStr(p, "query", ""));
                        result = d;
                        break;
                    }
                    case "capture":
                        result = CaptureRegion(
                            DictStr(p, "hwnd", ""),
                            DictInt(p, "originX", 0),
                            DictInt(p, "originY", 0),
                            DictInt(p, "targetW", 1920),
                            DictInt(p, "targetH", 1080),
                            DictBool(p, "hasCrop", false),
                            DictInt(p, "cropX", 0),
                            DictInt(p, "cropY", 0),
                            DictInt(p, "cropW", 0),
                            DictInt(p, "cropH", 0),
                            DictInt(p, "maxWidth", 1280),
                            DictInt(p, "maxHeight", 900),
                            DictStr(p, "overlay", "none"),
                            DictBool(p, "includeAccessibility", false),
                            DictStr(p, "format", "png"),
                            DictInt(p, "quality", 80),
                            DictInt(p, "maxAccessibilityNodes", 64)
                        );
                        break;
                    case "shutdown":
                        shouldExit = true;
                        result = true;
                        break;
                    default:
                        throw new ArgumentException("Unknown Win32 bridge method: " + method);
                }

                Dictionary<string, object> resp = new Dictionary<string, object>();
                resp["jsonrpc"] = "2.0";
                resp["id"] = reqId;
                resp["result"] = result;
                return SerializeJson(resp);
            }
            catch (Exception ex)
            {
                Dictionary<string, object> errObj = new Dictionary<string, object>();
                errObj["message"] = ex.Message;
                Dictionary<string, object> resp = new Dictionary<string, object>();
                resp["jsonrpc"] = "2.0";
                resp["id"] = reqId;
                resp["error"] = errObj;
                return SerializeJson(resp);
            }
        }

        public static string SerializeJson(object obj)
        {
            JavaScriptSerializer ser = new JavaScriptSerializer();
            ser.MaxJsonLength = int.MaxValue;
            return ser.Serialize(obj);
        }

        public static Dictionary<string, object> DeserializeJson(string json)
        {
            JavaScriptSerializer ser = new JavaScriptSerializer();
            ser.MaxJsonLength = int.MaxValue;
            return ser.Deserialize<Dictionary<string, object>>(json);
        }
    }
}
