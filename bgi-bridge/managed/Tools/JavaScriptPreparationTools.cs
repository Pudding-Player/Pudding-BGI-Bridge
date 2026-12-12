using System.Collections;
using System.Dynamic;
using System.Security.Cryptography;
using System.Text.Json;
using System.Text.Json.Nodes;
using BgiBridge.Bgi;
using BgiBridge.Catalog;
using BgiBridge.Protocol;

namespace BgiBridge.Tools;

public static class JavaScriptPreparationTools
{
    public static void Register(MethodRegistry registry)
    {
        const string id = "bgi.prepare_js_group";
        var guide = new AgentGuide("保存 JS 配置组", "用已安装 JS 的设置定义创建配置组，或按当前文件版本更新现有组中的目标脚本参数。",
            ["用户要求配置已安装或刚订阅的 JS，或为明确要求的运行准备入口。"],
            ["folderName 来自 JsScript；先读取 manifest、settingsUi 和 README；settings 只填写已定义参数。groupName 依据用户目标直接取简短自然名，如“莉奈娅挖矿”“兽怪暴徒”；不拼目录、作者、时间或参数长句，不为命名再次提问，缺省时自动生成。"],
            ["创建配置组；有 expectedSha256 时仅更新唯一匹配脚本的指定设置。"], "prepared=true、verified=true 表示已回读当前配置。",
            "用户只要求配置时，完成保存后结束。", "已有组的其余参数与任务保留。", [], "bridge-stable-operation");
        registry.Register(id, "scheduler", guide.Purpose, Prepare, readOnly: false, guide: guide, allowedDuringPreparation: true);
    }

    private static Task<object?> Prepare(JsonElement arguments, CancellationToken cancellation) => Ui.InvokeAsync<object?>(() =>
    {
        cancellation.ThrowIfCancellationRequested();
        var folder = arguments.GetProperty("folderName").GetString()!;
        if (folder.Length == 0 || folder.IndexOfAny(Path.GetInvalidFileNameChars()) >= 0 || folder is "." or "..")
            throw BridgeException.InvalidArgument("folderName 必须是已安装脚本的单层目录名。");
        var root = Path.Combine(AppContext.BaseDirectory, "User");
        var scriptPath = Path.Combine(root, "JsScript", folder);
        if (!Directory.Exists(scriptPath) || (File.GetAttributes(scriptPath) & FileAttributes.ReparsePoint) != 0)
            throw BridgeException.NotFound("目标 JS 未安装或目录不可直接使用。");
        var projectType = Reflect.FindType("BetterGenshinImpact.Core.Script.Project.ScriptProject") ?? throw BridgeException.Missing("宿主 JS 构造器不可用。");
        var script = Activator.CreateInstance(projectType, folder)!;
        var manifest = Reflect.Get(script, "Manifest")!;
        var definitions = Reflect.Call(manifest, "LoadSettingItems", scriptPath) as IEnumerable ?? throw BridgeException.Missing("脚本设置定义不可用。");
        var fields = definitions.Cast<object>().Where(item => !string.IsNullOrWhiteSpace(Reflect.Get(item, "Name") as string))
            .ToDictionary(item => (string)Reflect.Get(item, "Name")!, StringComparer.Ordinal);
        IDictionary<string, object?> settings = new ExpandoObject();
        foreach (var (key, definition) in fields)
        {
            if (Reflect.Get(definition, "Default") is { } defaultValue)
            {
                var value = JsonSerializer.SerializeToElement(defaultValue);
                if (value.ValueKind != JsonValueKind.Null) settings[key] = SettingValue(definition, value);
            }
        }
        var suppliedValues = new Dictionary<string, object?>(StringComparer.Ordinal);
        if (arguments.TryGetProperty("settings", out var supplied))
            foreach (var property in supplied.EnumerateObject())
            {
                if (!fields.TryGetValue(property.Name, out var definition)) throw BridgeException.InvalidArgument($"脚本没有定义参数 {property.Name}。");
                settings[property.Name] = suppliedValues[property.Name] = SettingValue(definition, property.Value);
            }
        var groupType = Reflect.FindType("BetterGenshinImpact.Core.Script.Group.ScriptGroup") ?? throw BridgeException.Missing("配置组构造器不可用。");
        var taskType = Reflect.FindType("BetterGenshinImpact.Core.Script.Group.ScriptGroupProject") ?? throw BridgeException.Missing("配置组项目构造器不可用。");
        var group = Activator.CreateInstance(groupType)!;
        var manifestName = Reflect.Get(manifest, "Name") as string;
        var name = arguments.TryGetProperty("groupName", out var selected) ? selected.GetString()!
            : GroupNaming.Default(string.IsNullOrWhiteSpace(manifestName) ? folder : manifestName, "脚本任务");
        if (name.Length == 0 || name.Length > 160 || name.IndexOfAny(Path.GetInvalidFileNameChars()) >= 0)
            throw BridgeException.InvalidArgument("groupName 必须是有效文件名。");
        var file = Path.Combine(root, "ScriptGroup", name + ".json");
        lock (PathingPreparationTools.GroupFileLock(file))
        {
            if (arguments.TryGetProperty("expectedSha256", out var expected))
                return UpdateSettings(file, name, folder, expected.GetString()!, suppliedValues, cancellation);
            if (File.Exists(file))
            {
                var current = File.ReadAllBytes(file);
                var projects = ReadGroup(current)?["projects"] as JsonArray;
                var project = projects?.Count == 1 ? projects[0] as JsonObject : null;
                if (project?["type"]?.GetValue<string>() != "Javascript"
                    || project["folderName"]?.GetValue<string>() != folder || project["status"]?.GetValue<string>() != "Enabled"
                    || !JsonNode.DeepEquals(project["jsScriptSettingsObject"], JsonSerializer.SerializeToNode(settings)))
                    throw new BridgeException("GROUP_CONFLICT", "已有同名组内容不同，未覆盖。", 409);
                return Receipt(name, current, reused: true, updated: false);
            }
            Reflect.Set(group, "Name", name);
            var task = Activator.CreateInstance(taskType, script)!;
            Reflect.Set(task, "Index", 1);
            Reflect.Set(task, "JsScriptSettingsObject", settings);
            ((IList)Reflect.Get(group, "Projects")!).Add(task);
            cancellation.ThrowIfCancellationRequested();
            Reflect.Call(group, "WriteToFileAtomically", file);
            var bytes = File.ReadAllBytes(file);
            var written = ReadGroup(bytes);
            if (written?["name"]?.GetValue<string>() != name
                || !JsonNode.DeepEquals(ScriptSettings(written, folder), JsonSerializer.SerializeToNode(settings)))
                throw BridgeException.Failed("保存后回读的脚本配置与请求不符。");
            return Receipt(name, bytes, reused: false, updated: false);
        }
    });

    private static JsonObject ScriptSettings(JsonNode? group, string folder)
    {
        var matches = (group?["projects"] as JsonArray)?.OfType<JsonObject>().Where(item =>
            item["type"]?.GetValue<string>() == "Javascript"
            && item["folderName"]?.GetValue<string>() == folder).ToArray();
        if (matches?.Length != 1)
            throw new BridgeException("GROUP_CONFLICT", "目标组中没有唯一匹配的 JS 脚本项目。", 409);
        var item = matches[0];
        if (item["jsScriptSettingsObject"] is null)
            item["jsScriptSettingsObject"] = new JsonObject();
        return item["jsScriptSettingsObject"] as JsonObject ?? throw BridgeException.Failed("脚本设置字段不是对象。");
    }

    private static object UpdateSettings(string file, string name, string folder, string expected,
        IReadOnlyDictionary<string, object?> changes, CancellationToken cancellation)
    {
        if (changes.Count == 0) throw BridgeException.InvalidArgument("更新已有组时须指定要修改的 settings。");
        if (!File.Exists(file)) throw BridgeException.NotFound("要更新的配置组不存在。");
        if ((File.GetAttributes(file) & FileAttributes.ReparsePoint) != 0)
            throw BridgeException.InvalidArgument("配置组文件不可直接使用。");
        var bytes = File.ReadAllBytes(file);
        CheckVersion(bytes, expected);
        var before = ReadGroup(bytes);
        var target = before?.DeepClone() ?? throw BridgeException.Failed("配置组文件解析失败。");
        var settings = ScriptSettings(target, folder);
        foreach (var (key, value) in changes)
            settings[key] = JsonSerializer.SerializeToNode(value);
        if (JsonNode.DeepEquals(before, target)) return Receipt(name, bytes, reused: true, updated: false);
        var temporary = file + ".js-settings.tmp";
        var ownsTemporary = false;
        try
        {
            using (var stream = new FileStream(temporary, FileMode.CreateNew, FileAccess.Write, FileShare.None))
            {
                ownsTemporary = true;
                JsonSerializer.Serialize(stream, target, new JsonSerializerOptions { WriteIndented = true });
                stream.Flush(flushToDisk: true);
            }
            cancellation.ThrowIfCancellationRequested();
            CheckVersion(File.ReadAllBytes(file), expected);
            File.Move(temporary, file, overwrite: true);
            ownsTemporary = false;
        }
        finally
        {
            if (ownsTemporary) File.Delete(temporary);
        }
        var written = File.ReadAllBytes(file);
        if (!JsonNode.DeepEquals(ReadGroup(written), target))
            throw BridgeException.Failed("保存后回读的配置组与预期不符。");
        return Receipt(name, written, reused: false, updated: true);
    }

    private static string Sha256(byte[] bytes) => Convert.ToHexString(SHA256.HashData(bytes)).ToLowerInvariant();
    private static JsonNode? ReadGroup(byte[] bytes) =>
        JsonNode.Parse(bytes.AsSpan().StartsWith(System.Text.Encoding.UTF8.Preamble) ? bytes.AsSpan(3) : bytes);

    private static void CheckVersion(byte[] bytes, string expected)
    {
        if (!string.Equals(Sha256(bytes), expected, StringComparison.OrdinalIgnoreCase))
            throw new BridgeException("VERSION_CONFLICT", "配置组版本已变化，未提交，请重新读取后重试。", 409);
    }

    private static object Receipt(string name, byte[] bytes, bool reused, bool updated) => new
    {
        prepared = true, groupName = name, reused, updated, sha256 = Sha256(bytes), verified = true,
        verificationScope = "configReadBack", verificationReason = "已回读并核验配置组和目标脚本参数。",
    };

    private static object? SettingValue(object definition, JsonElement value)
    {
        var kind = Reflect.Get(definition, "Type") as string;
        var options = (Reflect.Get(definition, "Options") as IEnumerable)?.Cast<object>().Select(item => item.ToString()!).ToArray();
        if (kind == "checkbox" && value.ValueKind is JsonValueKind.True or JsonValueKind.False) return value.GetBoolean();
        if (kind == "input-text" && value.ValueKind is JsonValueKind.String or JsonValueKind.Number) return value.ToString();
        if (kind == "select" && value.ValueKind == JsonValueKind.String && (options is null || options.Contains(value.GetString()))) return value.GetString();
        if (kind == "multi-checkbox" && value.ValueKind == JsonValueKind.Array
            && value.EnumerateArray().All(item => item.ValueKind == JsonValueKind.String && (options is null || options.Contains(item.GetString()))))
            return value.EnumerateArray().Select(item => item.GetString()!).ToList();
        if (kind == "cascade-select" && value.ValueKind == JsonValueKind.String
            && Reflect.Get(definition, "CascadeOptions") is IDictionary cascade
            && cascade.Values.Cast<IEnumerable>().SelectMany(group => group.Cast<object>()).Any(option => option.ToString() == value.GetString()))
            return value.GetString();
        throw BridgeException.InvalidArgument($"参数 {Reflect.Get(definition, "Name")} 的值不符合脚本定义（{kind}）。");
    }
}
