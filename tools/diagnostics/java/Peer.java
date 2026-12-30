// SPDX-License-Identifier: MIT
package oms.diagnostics;

import com.google.gson.*;
import com.google.gson.stream.JsonReader;
import java.io.*;
import java.net.URI;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.util.*;

/** Pull-only, full-text, one-document LSP. The compiler receives bytes, never a workspace path. */
public final class Peer {
    public record Report(JsonArray items, boolean incomplete) {}
    public interface Compiler {
        String language();
        String extension();
        String serverName();
        Report analyze(String name, String source) throws Exception;
    }
    private static final int MAX_FRAME = 2 * 1024 * 1024;
    private static final int MAX_SOURCE = 256 * 1024;
    private static final String ROOT = "/__oms_c_lsp_buffers/";
    private final InputStream input = new BufferedInputStream(System.in);
    private final OutputStream output = new BufferedOutputStream(System.out);
    private final Compiler compiler;
    private String uri, name, source;
    private long version;
    private boolean initialized, shutdown;

    private Peer(Compiler compiler) { this.compiler = compiler; }
    public static void run(Compiler compiler) throws Exception { new Peer(compiler).loop(); }
    private static void require(boolean value) {
        if (!value) throw new IllegalArgumentException("invalid diagnostic request");
    }
    private static String str(JsonObject o, String key) {
        JsonPrimitive p = o.getAsJsonPrimitive(key); require(p.isString()); return p.getAsString();
    }
    private static long integer(JsonObject o, String key) {
        JsonPrimitive p = o.getAsJsonPrimitive(key);
        require(p.isNumber());
        return p.getAsBigDecimal().longValueExact();
    }
    private static JsonObject object(Object... pairs) {
        JsonObject o = new JsonObject();
        for (int i = 0; i < pairs.length; i += 2) {
            String key = (String)pairs[i]; Object value = pairs[i+1];
            if (value instanceof String s) o.addProperty(key, s);
            else if (value instanceof Number n) o.addProperty(key, n);
            else if (value instanceof Boolean b) o.addProperty(key, b);
            else o.add(key, (JsonElement)value);
        }
        return o;
    }
    /** Offset units are raw UTF-16 chars; unlike compiler line/column, tabs do not expand. */
    public static final class Lines {
        private final int[] starts;
        private final String text;
        public Lines(String text) {
            this.text = text;
            int[] tmp = new int[text.length()+1]; int n = 1;
            for (int i=0;i<text.length();i++) {
                char c = text.charAt(i);
                if (c == '\r' && i+1 < text.length() && text.charAt(i+1)=='\n') i++;
                if (c=='\r' || c=='\n') tmp[n++] = i+1;
            }
            starts = Arrays.copyOf(tmp,n);
        }
        public JsonObject pos(long value) {
            require(value >= 0 && value <= text.length()); int i = (int)value;
            int idx=Arrays.binarySearch(starts,i); if (idx<0) idx= -idx-2;
            // Some compiler spans point between the two code units of CRLF.
            if (i>0 && i<text.length() && text.charAt(i-1)=='\r' && text.charAt(i)=='\n') i--;
            return object("line",idx,"character",i-starts[idx]);
        }
        public JsonObject diagnostic(long start, long end, int severity, String code, String message) {
            require(start <= end && severity >= 1 && severity <= 4);
            if (message.length()>512) {
                int n=512;
                if (Character.isHighSurrogate(message.charAt(n-1))) n--;
                message=message.substring(0,n)+"…";
            }
            return object("range",object("start",pos(start),"end",pos(end)),"severity",severity,
                "code",code,"message",message);
        }
    }
    private JsonObject read() throws IOException {
        int n=0, bytes=0, length=-1;
        byte[] header = new byte[4096];
        for (;;) {
            int c=input.read();
            if (c<0 && bytes==0) return null;
            if (c<0 || ++bytes>header.length || c>127) throw new IOException("invalid LSP header");
            if(c=='\n') {
                require(n>0 && header[n-1]=='\r');
                if(n==1) break;
                String line=new String(header,0,n-1,StandardCharsets.US_ASCII);
                int sep=line.indexOf(':'); require(sep>0);
                if(line.substring(0,sep).equalsIgnoreCase("Content-Length")) {
                    String v=line.substring(sep+1).trim();
                    require(length==-1 && v.matches("[0-9]{1,7}"));
                    length=Integer.parseInt(v);
                }
                n=0;
            } else header[n++]=(byte)c;
        }
        require(length>0 && length<=MAX_FRAME);
        byte[] frame=input.readNBytes(length); if(frame.length!=length) throw new EOFException();
        String body=StandardCharsets.UTF_8.newDecoder().decode(ByteBuffer.wrap(frame)).toString();
        JsonReader reader=new JsonReader(new StringReader(body)); reader.setStrictness(Strictness.STRICT);
        reader.setNestingLimit(64);
        JsonElement msg=JsonParser.parseReader(reader); require(reader.peek()==com.google.gson.stream.JsonToken.END_DOCUMENT);
        return msg.getAsJsonObject();
    }
    private void reply(JsonElement id,String kind,JsonElement value) throws IOException {
        byte[] data=object("jsonrpc","2.0","id",id,kind,value).toString().getBytes(StandardCharsets.UTF_8);
        require(data.length<=MAX_FRAME);
        output.write(("Content-Length: "+data.length+"\r\n\r\n").getBytes(StandardCharsets.US_ASCII));
        output.write(data); output.flush();
    }
    private void setText(String text) {
        require(text.length() <= MAX_SOURCE && text.getBytes(StandardCharsets.UTF_8).length <= MAX_SOURCE);
        source=text;
    }
    private void loop() throws Exception {
        for(JsonObject msg;(msg=read())!=null;) {
            require("2.0".equals(str(msg,"jsonrpc")));
            String method=str(msg,"method");
            JsonElement id=msg.get("id");
            if(id!=null) require(id.isJsonPrimitive() && id.getAsJsonPrimitive().isNumber());
            if("exit".equals(method)) return;
            JsonObject p=msg.getAsJsonObject("params");
            if("initialize".equals(method)) {
                require(!initialized && id!=null);
                reply(id,"result",object("serverInfo",object("name",compiler.serverName(),"version","1"),"capabilities",object("positionEncoding","utf-16",
                    "textDocumentSync",object("openClose",true,"change",1),
                    "diagnosticProvider",object("interFileDependencies",false,"workspaceDiagnostics",false))));
                initialized=true; continue;
            }
            require(initialized && !shutdown);
            switch(method) {
            case "initialized", "$/cancelRequest", "$/setTrace" -> { }
            case "textDocument/didOpen" -> {
                JsonObject d=p.getAsJsonObject("textDocument");
                String u=str(d,"uri");
                URI parsed=URI.create(u);
                String path=parsed.getPath();
                require(id==null && uri==null && "file".equals(parsed.getScheme())
                    && parsed.getRawAuthority()==null && parsed.getRawQuery()==null && parsed.getRawFragment()==null
                    && path!=null && path.startsWith(ROOT) && path.endsWith(compiler.extension())
                    && compiler.language().equals(str(d,"languageId")));
                String base=path.substring(path.lastIndexOf('/')+1);
                require(base.length()<=255 && !base.chars().anyMatch(c->c<32 || c==127 || c=='\\'));
                setText(str(d,"text")); version=integer(d,"version"); uri=u; name=base;
            }
            case "textDocument/didChange" -> {
                JsonObject d=p.getAsJsonObject("textDocument"); long next=integer(d,"version");
                require(id==null && uri!=null && uri.equals(str(d,"uri")) && next>version);
                JsonArray changes=p.getAsJsonArray("contentChanges"); require(changes.size()==1);
                JsonObject c=changes.get(0).getAsJsonObject(); require(!c.has("range") && !c.has("rangeLength"));
                setText(str(c,"text")); version=next;
            }
            case "textDocument/didClose" -> {
                require(id==null && uri!=null && uri.equals(str(p.getAsJsonObject("textDocument"),"uri")));
                uri=null; source=null; name=null;
            }
            case "textDocument/diagnostic" -> {
                require(id!=null && uri!=null && uri.equals(str(p.getAsJsonObject("textDocument"),"uri")));
                try {
                    Report report=compiler.analyze(name,source);
                    require(report.items().size()<=256);
                    JsonObject response=object("kind","full","items",report.items());
                    if(report.incomplete()) response.addProperty("omsIncomplete",true);
                    reply(id,"result",response);
                } catch(Exception e) {
                    // A lost compiler, unavailable references, or exceeded bounds is not a clean file.
                    reply(id,"error",object("code",-32603,"message","Standalone diagnostics unavailable"));
                }
            }
            case "shutdown" -> { require(id!=null); reply(id,"result",JsonNull.INSTANCE); shutdown=true; }
            default -> { if(id!=null) reply(id,"error",object("code",-32601,"message","Unsupported")); }
            }
        }
    }
}
