// SPDX-License-Identifier: MIT
using System.Buffers;
using System.Collections.Immutable;
using System.Globalization;
using System.Reflection;
using System.Text;
using System.Text.Json;
using Microsoft.CodeAnalysis;
using Microsoft.CodeAnalysis.CSharp;
using Microsoft.CodeAnalysis.Text;

internal static class Program {
    const int MaxFrame=2*1024*1024, MaxSource=256*1024;
    static readonly UTF8Encoding Utf8 = new(false,true);
    static readonly Stream Input = new BufferedStream(Console.OpenStandardInput());
    static readonly Stream Output = new BufferedStream(Console.OpenStandardOutput());
    static readonly ImmutableArray<MetadataReference> References = LoadReferences();

    static void Check(bool ok) { if(!ok) throw new InvalidDataException("invalid diagnostic request"); }
    static string Str(JsonElement e,string key) => e.GetProperty(key).GetString() ?? throw new InvalidDataException();
    static ImmutableArray<MetadataReference> LoadReferences() {
        // Metadata-only reference assemblies embedded at package build, never host TPA, GAC or project references.
        var refs=ImmutableArray.CreateBuilder<MetadataReference>();
        foreach(var n in new[]{"System.Runtime","System.Collections","System.Console","System.Linq","System.Threading.Tasks","netstandard"}) {
            using var stream=typeof(Program).Assembly.GetManifestResourceStream($"oms.ref.{n}.dll")
                ?? throw new InvalidDataException("missing reference image");
            refs.Add(MetadataReference.CreateFromStream(stream));
        }
        return refs.ToImmutable();
    }

    static JsonDocument? Read() {
        byte[] header=new byte[4096]; int used=0, len=0, length=-1;
        for (;;) {
            int c=Input.ReadByte(); if(c<0 && used==0) return null;
            Check(c>=0 && c<=127 && ++used<=header.Length);
            if(c==10) {
                Check(len>0 && header[len-1]==13);
                if(len==1) break;
                var line=Encoding.ASCII.GetString(header,0,len-1);
                int idx=line.IndexOf(':'); Check(idx>0);
                if(line[..idx].Equals("Content-Length",StringComparison.OrdinalIgnoreCase)) {
                    Check(length==-1 && int.TryParse(line[(idx+1)..].Trim(),NumberStyles.None,CultureInfo.InvariantCulture,out length));
                }
                len=0;
            } else header[len++]=(byte)c;
        }
        Check(length>0 && length<=MaxFrame);
        var data=new byte[length]; Input.ReadExactly(data);
        return JsonDocument.Parse(data,new JsonDocumentOptions{MaxDepth=64});
    }
    static void Reply(int id, bool error, Action<Utf8JsonWriter> result) {
        var buf=new ArrayBufferWriter<byte>();
        using(var w=new Utf8JsonWriter(buf)) {
            w.WriteStartObject(); w.WriteString("jsonrpc","2.0"); w.WriteNumber("id",id);
            w.WritePropertyName(error?"error":"result"); result(w); w.WriteEndObject();
        }
        Check(buf.WrittenCount<=MaxFrame);
        Output.Write(Encoding.ASCII.GetBytes($"Content-Length: {buf.WrittenCount}\r\n\r\n"));
        Output.Write(buf.WrittenSpan); Output.Flush();
    }
    static void Error(int id,int code,string message) => Reply(id,true,w=>{
        w.WriteStartObject(); w.WriteNumber("code",code); w.WriteString("message",message); w.WriteEndObject();
    });
    static void Position(Utf8JsonWriter w,LinePosition p) {
        w.WriteStartObject(); w.WriteNumber("line",p.Line); w.WriteNumber("character",p.Character); w.WriteEndObject();
    }
    static void Analyze(Utf8JsonWriter w,string source) {
        // Fixed, regular language mode. No project/filepath, scripting, path resolvers, emit, analyzers or generators.
        var tree=CSharpSyntaxTree.ParseText(SourceText.From(source,Encoding.UTF8),
            new CSharpParseOptions(LanguageVersion.CSharp14,DocumentationMode.Parse,SourceCodeKind.Regular));
        var options=new CSharpCompilationOptions(OutputKind.DynamicallyLinkedLibrary,concurrentBuild:false,
            deterministic:true,metadataReferenceResolver:null,sourceReferenceResolver:null,xmlReferenceResolver:null);
        // Top-level programs without a project are valid. A DLL incorrectly emits CS8805 for every one.
        if(tree.GetRoot() is Microsoft.CodeAnalysis.CSharp.Syntax.CompilationUnitSyntax unit &&
            unit.Members.Any(m=>m is Microsoft.CodeAnalysis.CSharp.Syntax.GlobalStatementSyntax))
            options=options.WithOutputKind(OutputKind.ConsoleApplication);
        var compilation=CSharpCompilation.Create("OmsStandalone",new[]{tree},References,options);
        bool incomplete=tree.GetDiagnostics().Any(d=>d.Severity==DiagnosticSeverity.Error);
        w.WriteStartObject(); w.WriteString("kind","full"); w.WriteStartArray("items"); int n=0;
        foreach(var d in compilation.GetDiagnostics()) {
            if(d.Severity is not (DiagnosticSeverity.Error or DiagnosticSeverity.Warning)) continue;
            // Use the physical span in the admitted buffer, never #line's user-supplied path/line.
            Check(d.Location.SourceTree==tree && ++n<=256);
            // Roslyn may return just a binding/import/receiver error and omit a still-present
            // argument diagnostic. Conservatively count deltas only for local conversion errors;
            // every other compiler error (including codes added by future releases) stays visible as partial.
            if(d.Severity==DiagnosticSeverity.Error && d.Id is not ("CS0029" or "CS0266" or "CS0030" or "CS1503"))
                incomplete=true;
            var text=tree.GetText();
            // LSP treats CR, LF and CRLF as newline, not C#'s NEL/LS/PS.
            // Reject those nonportable newline forms rather than misattribute ranges.
            var span=text.Lines.GetLinePositionSpan(d.Location.SourceSpan);
            string message=d.GetMessage(CultureInfo.InvariantCulture);
            if(message.Length>512) message=message[..(char.IsHighSurrogate(message[511])?511:512)]+"…";
            w.WriteStartObject(); w.WriteStartObject("range");
            w.WritePropertyName("start"); Position(w,span.Start); w.WritePropertyName("end"); Position(w,span.End);
            w.WriteEndObject(); w.WriteNumber("severity",d.Severity==DiagnosticSeverity.Error?1:2);
            w.WriteString("code",d.Id); w.WriteString("message",message); w.WriteEndObject();
        }
        w.WriteEndArray(); if(incomplete) w.WriteBoolean("omsIncomplete",true); w.WriteEndObject();
    }
    static string GetSource(JsonElement value) {
        var s=Str(value,"text"); Check(s.Length<=MaxSource && Utf8.GetByteCount(s)<=MaxSource); return s;
    }
    static void Main() {
        string? uri=null, source=null; int version=0; bool initialized=false, shutdown=false;
        while(true) {
            using var frame=Read(); if(frame is null) return;
            var m=frame.RootElement; Check(Str(m,"jsonrpc")=="2.0"); string method=Str(m,"method");
            bool request=m.TryGetProperty("id",out var idNode); int id=request?idNode.GetInt32():0;
            m.TryGetProperty("params",out var p);
            if(method=="exit") return;
            if(method=="initialize") {
                Check(request && !initialized);
                Reply(id,false,w=>w.WriteRawValue("""{"serverInfo":{"name":"oms-roslyn","version":"1"},"capabilities":{"positionEncoding":"utf-16","textDocumentSync":{"openClose":true,"change":1},"diagnosticProvider":{"interFileDependencies":false,"workspaceDiagnostics":false}}}"""));
                initialized=true; continue;
            }
            Check(initialized && !shutdown);
            switch(method) {
            case "initialized": case "$/setTrace": case "$/cancelRequest": break;
            case "textDocument/didOpen": {
                var d=p.GetProperty("textDocument"); string u=Str(d,"uri");
                Check(!request && uri==null && u.StartsWith("file:///__oms_c_lsp_buffers/",StringComparison.Ordinal)
                    && u.EndsWith(".cs",StringComparison.Ordinal) && Str(d,"languageId")=="csharp");
                uri=u; source=GetSource(d); version=d.GetProperty("version").GetInt32(); break;
            }
            case "textDocument/didChange": {
                var d=p.GetProperty("textDocument"); int next=d.GetProperty("version").GetInt32();
                Check(!request && uri!=null && uri==Str(d,"uri") && next>version);
                var changes=p.GetProperty("contentChanges");
                Check(changes.GetArrayLength()==1 && !changes[0].TryGetProperty("range",out _)
                    && !changes[0].TryGetProperty("rangeLength",out _));
                source=GetSource(changes[0]); version=next; break;
            }
            case "textDocument/didClose":
                Check(!request && uri!=null && uri==Str(p.GetProperty("textDocument"),"uri")); uri=null;source=null; break;
            case "textDocument/diagnostic":
                Check(request && uri!=null && uri==Str(p.GetProperty("textDocument"),"uri") && source!=null);
                try {
                    Check(source!.IndexOfAny(new[]{'\u0085','\u2028','\u2029'})==-1);
                    Reply(id,false,w=>Analyze(w,source));
                } catch(Exception ex) when(ex is not OutOfMemoryException and not IOException) {
                    Error(id,-32603,"Standalone diagnostics unavailable");
                }
                break;
            case "shutdown": Check(request); Reply(id,false,w=>w.WriteNullValue()); shutdown=true; break;
            default: if(request) Error(id,-32601,"Unsupported"); break;
            }
        }
    }
}
