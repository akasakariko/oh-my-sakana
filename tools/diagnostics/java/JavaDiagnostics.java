// SPDX-License-Identifier: MIT
package oms.diagnostics;

import com.google.gson.JsonArray;
import com.sun.source.util.JavacTask;
import javax.tools.*;
import java.io.Writer;
import java.net.URI;
import java.nio.charset.StandardCharsets;
import java.util.*;

/** JDK front end only: no task.call, class generation, source lookup or annotation processors. */
public final class JavaDiagnostics implements Peer.Compiler {
    public static void main(String[] args) throws Exception { Peer.run(new JavaDiagnostics()); }
    public String serverName() { return "oms-javac"; }
    public String language() { return "java"; }
    public String extension() { return ".java"; }
    public Peer.Report analyze(String name, String source) throws Exception {
        if (name.equals("module-info.java")) throw new IllegalArgumentException("requires a project");
        var unit = new SimpleJavaFileObject(new URI("mem",null,"/"+name,null),JavaFileObject.Kind.SOURCE) {
            @Override public CharSequence getCharContent(boolean ignoreEncodingErrors) { return source; }
        };
        var lines = new Peer.Lines(source);
        var rows = new JsonArray();
        boolean[] partial={false};
        DiagnosticListener<JavaFileObject> listener = d -> {
            int severity;
            switch (d.getKind()) {
                case ERROR -> severity=1;
                case WARNING,MANDATORY_WARNING -> severity=2;
                default -> { return; }
            }
            if (rows.size()>=256 || d.getSource()==null || !unit.toUri().equals(d.getSource().toUri()))
                throw new IllegalStateException("invalid or excessive javac result");
            long start = d.getStartPosition()==Diagnostic.NOPOS ? d.getPosition() : d.getStartPosition();
            long end = d.getEndPosition()==Diagnostic.NOPOS ? start : d.getEndPosition();
            // Binding, visibility and ambiguous overload failures can hide unrelated type findings.
            // Only a resolved local value/argument mismatch is positive evidence of a complete phase.
            // Unknown future javac codes remain visible but cannot establish New/Cleared.
            if(severity==1 && !Set.of("compiler.err.prob.found.req","compiler.err.cant.apply.symbol").contains(d.getCode()))
                partial[0]=true;
            rows.add(lines.diagnostic(start,end,severity,d.getCode(),d.getMessage(Locale.ROOT)));
        };
        JavaCompiler compiler=Objects.requireNonNull(ToolProvider.getSystemJavaCompiler());
        try(var files=compiler.getStandardFileManager(listener,Locale.ROOT,StandardCharsets.UTF_8)) {
            // Empty, not the current directory. This instance is never shared across snapshots.
            for (var loc: List.of(StandardLocation.CLASS_PATH, StandardLocation.SOURCE_PATH,
                    StandardLocation.MODULE_PATH, StandardLocation.ANNOTATION_PROCESSOR_PATH))
                files.setLocationFromPaths(loc,List.of());
            JavacTask task=(JavacTask)compiler.getTask(Writer.nullWriter(),files,listener,
                List.of("-proc:none","-implicit:none","-Xmaxerrs","257","-Xmaxwarns","257"),
                null,List.of(unit));
            task.setProcessors(List.of());
            task.parse();
            // Syntax can prevent javac from attributing unrelated declarations. Show rows, not a false clear.
            partial[0] |= rows.asList().stream().anyMatch(r->r.getAsJsonObject().get("severity").getAsInt()==1);
            task.analyze();
        }
        return new Peer.Report(rows,partial[0]);
    }
}
