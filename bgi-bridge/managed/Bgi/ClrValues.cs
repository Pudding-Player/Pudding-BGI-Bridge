using System.Reflection;
using System.Runtime.CompilerServices;
using System.Text.Json;
using BgiBridge.Catalog;
using BgiBridge.Protocol;

namespace BgiBridge.Bgi;

/// <summary>闭合的数据契约。预览只校验数据，实际构造留到已授权的执行阶段。</summary>
internal static class ClrValues
{
    internal sealed record Field(string Name, Shape Type, PropertyInfo Property, ParameterInfo Parameter);
    internal sealed record Shape(Type Type, JsonElement Schema, Shape? Element = null, bool MutableList = false,
        ConstructorInfo? Constructor = null, Field[]? Fields = null, Shape? Nullable = null)
    {
        public object? Bind(JsonElement value, bool construct)
        {
            if (value.ValueKind == JsonValueKind.Null && Nullable is not null)
                return null;
            if (Nullable is not null)
                return Nullable.Bind(value, construct);
            if (Element is not null)
            {
                System.Collections.IList? data = !construct ? null
                    : MutableList ? (System.Collections.IList)Activator.CreateInstance(Type)!
                    : Array.CreateInstance(Element.Type, value.GetArrayLength());
                var index = 0;
                foreach (var item in value.EnumerateArray())
                {
                    var bound = Element.Bind(item, construct);
                    if (data is null) continue;
                    if (MutableList) data.Add(bound);
                    else data[index++] = bound;
                }
                return data;
            }
            if (Fields is not null)
            {
                var args = Fields.Select(field => value.TryGetProperty(field.Name, out var supplied)
                    ? field.Type.Bind(supplied, construct) : field.Parameter.DefaultValue).ToArray();
                return construct ? Constructor!.Invoke(args) : null;
            }
            return JsonSerializer.Deserialize(value, Type, ValueContract.Json);
        }

        public object? Project(object? value)
        {
            if (value is null)
                return null;
            if (Nullable is not null)
                return Nullable.Project(value);
            if (Element is not null)
            {
                var items = new List<object?>();
                foreach (var item in (System.Collections.IEnumerable)value)
                {
                    if (items.Count == 1000)
                        throw new InvalidOperationException("本体返回集合超过契约上限。");
                    items.Add(Element.Project(item));
                }
                return items;
            }
            return Fields is null ? JsonSerializer.SerializeToElement(value, Type, ValueContract.Json)
                : Fields.ToDictionary(field => field.Name, field => field.Type.Project(field.Property.GetValue(value)));
        }
    }

    internal static Shape? Describe(Type type, int depth = 0)
    {
        if (depth > 5)
            return null;
        if (Nullable.GetUnderlyingType(type) is { } underlying)
        {
            var inner = Describe(underlying, depth + 1);
            return inner is null ? null : new(type, JsonSerializer.SerializeToElement(new
            {
                anyOf = new[] { inner.Schema, ArgumentSchema.Parse("""{"type":"null"}""") },
            }), Nullable: inner);
        }
        var generic = type.IsGenericType ? type.GetGenericTypeDefinition() : null;
        var list = generic == typeof(List<>) || generic == typeof(System.Collections.ObjectModel.ObservableCollection<>);
        var elementType = type.IsSZArray ? type.GetElementType()
            : list || generic == typeof(IReadOnlyList<>) || generic == typeof(IReadOnlyCollection<>)
                ? type.GetGenericArguments()[0] : null;
        if (elementType is not null)
        {
            var element = Describe(elementType, depth + 1);
            return element is null ? null : new(type, JsonSerializer.SerializeToElement(new
            {
                type = "array", items = element.Schema, maxItems = 1000,
            }), Element: element, MutableList: list);
        }
        if (ValueContract.Schema(type) is { } scalarOrCollection)
            return new(type, scalarOrCollection);
        return DescribeRecord(type, depth);
    }

    private static Shape? DescribeRecord(Type type, int depth)
    {
        // A sealed positional record owns its data. Services, WPF types and open object graphs
        // cannot qualify. Require compiler-generated property accessors and an exact constructor.
        if (!ClrFallback.Business(type) || !type.IsVisible || !type.IsSealed
            || type.BaseType != typeof(object) || type.IsGenericType
            || typeof(IDisposable).IsAssignableFrom(type)
            || type.GetMethod("<Clone>$", BindingFlags.Instance | BindingFlags.Public)
                ?.IsDefined(typeof(CompilerGeneratedAttribute)) != true)
            return null;
        var constructors = type.GetConstructors();
        if (constructors.Length != 1)
            return null;
        var parameters = constructors[0].GetParameters();
        var properties = type.GetProperties(BindingFlags.Public | BindingFlags.Instance | BindingFlags.DeclaredOnly);
        if (parameters.Length is 0 or > 32 || parameters.Length != properties.Length)
            return null;
        var fields = new List<Field>();
        foreach (var parameter in parameters)
        {
            if (parameter.Name is not { } name || ClrFallback.Forbidden(name))
                return null;
            var property = properties.SingleOrDefault(p => p.Name == name && p.PropertyType == parameter.ParameterType);
            if (property?.GetMethod?.IsDefined(typeof(CompilerGeneratedAttribute)) != true
                || property.GetIndexParameters().Length != 0
                || property.GetSetMethod()?.ReturnParameter.GetRequiredCustomModifiers().Contains(typeof(IsExternalInit)) != true
                || Describe(parameter.ParameterType, depth + 1) is not { } shape)
                return null;
            fields.Add(new(JsonNamingPolicy.CamelCase.ConvertName(name), shape, property, parameter));
        }
        if (fields.Select(field => field.Name).Distinct(StringComparer.Ordinal).Count() != fields.Count)
            return null;
        var schema = AgentSchemas.Object(fields.Select(field =>
            (field.Name, field.Type.Schema, !field.Parameter.IsOptional)).ToArray());
        return new(type, schema, Constructor: constructors[0], Fields: fields.ToArray());
    }
}
