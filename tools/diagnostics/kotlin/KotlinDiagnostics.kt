// SPDX-License-Identifier: MIT
package oms.diagnostics

import com.google.gson.JsonArray
import com.intellij.openapi.util.Disposer
import org.jetbrains.kotlin.KtInMemoryTextSourceFile
import org.jetbrains.kotlin.KtSourceFile
import org.jetbrains.kotlin.cli.common.messages.*
import org.jetbrains.kotlin.cli.jvm.compiler.EnvironmentConfigFiles
import org.jetbrains.kotlin.cli.jvm.compiler.createLibraryListForJvm
import org.jetbrains.kotlin.cli.jvm.compiler.legacy.pipeline.createProjectEnvironment
import org.jetbrains.kotlin.cli.jvm.config.addJvmClasspathRoot
import org.jetbrains.kotlin.cli.jvm.config.configureJdkClasspathRoots
import org.jetbrains.kotlin.cli.pipeline.jvm.JvmFrontendPipelinePhase
import org.jetbrains.kotlin.config.*
import org.jetbrains.kotlin.diagnostics.DiagnosticReporterFactory
import org.jetbrains.kotlin.diagnostics.Severity
import org.jetbrains.kotlin.fir.pipeline.buildFirViaLightTree
import org.jetbrains.kotlin.fir.pipeline.resolveAndCheckFir
import org.jetbrains.kotlin.fir.pipeline.runPlatformCheckers
import org.jetbrains.kotlin.name.Name
import java.io.File

/** JetBrains' K2 light-tree + FIR analyzer. Never requests FIR-to-IR, backend, scripting or plugin phases. */
class KotlinDiagnostics : Peer.Compiler {
    companion object { @JvmStatic fun main(args: Array<String>) = Peer.run(KotlinDiagnostics()) }
    override fun serverName() = "oms-k2"
    override fun language() = "kotlin"
    override fun extension() = ".kt"
    override fun analyze(name: String, source: String): Peer.Report {
        // Unlike PSI readers, K2's light-tree expects normalized newlines. LSP's physical UTF-16 line/columns
        // remain the same when CRLF is normalized; use the same buffer for both compiler and range translation.
        val text = source.replace("\r\n", "\n").replace('\r','\n')
        val path = "/__oms_c_lsp_buffers/$name"
        val messages = object: MessageCollector {
            var failed = false
            override fun clear() { failed = false }
            override fun hasErrors() = failed
            override fun report(severity: CompilerMessageSeverity, message: String, location: CompilerMessageSourceLocation?) {
                if (severity.isError) failed = true
            }
        }
        val config = CompilerConfiguration().apply {
            put(CommonConfigurationKeys.MODULE_NAME,"oms_single")
            put(CommonConfigurationKeys.MESSAGE_COLLECTOR_KEY,messages)
            put(CommonConfigurationKeys.LANGUAGE_VERSION_SETTINGS, LanguageVersionSettingsImpl.DEFAULT)
            put(JVMConfigurationKeys.JDK_HOME, File(System.getProperty("java.home")))
            // The launch recipe fixes this property; no Kotlin home, project classpath, script or PATH discovery.
            addJvmClasspathRoot(File(checkNotNull(System.getProperty("oms.kotlin.stdlib"))))
            configureJdkClasspathRoots()
        }
        val disposable = Disposer.newDisposable()
        try {
            val env = createProjectEnvironment(config,disposable,EnvironmentConfigFiles.JVM_CONFIG_FILES,messages)
            check(!messages.hasErrors())
            val libs = createLibraryListForJvm("oms_single",config,emptyList())
            val file: KtSourceFile = KtInMemoryTextSourceFile(name,path,text)
            val reporter = DiagnosticReporterFactory.createPendingReporter(messages)
            val sessions = JvmFrontendPipelinePhase.prepareJvmSessions(
                files=listOf(file), rootModuleName=Name.special("<oms_single>"), configuration=config,
                projectEnvironment=env, librariesScope=env.getSearchScopeForProjectLibraries(), libraryList=libs,
                isCommonSource={false}, isScript={false}, fileBelongsToModule={_,_->false},
                createProviderAndScopeForIncrementalCompilation={null}
            )
            var partial=false
            val outputs=sessions.map { (session,inputs) ->
                val raw=session.buildFirViaLightTree(inputs,reporter,null)
                partial = partial || reporter.diagnostics.any { it.severity==Severity.ERROR }
                resolveAndCheckFir(session,raw,reporter)
            }
            outputs.runPlatformCheckers(reporter)
            val lines=Peer.Lines(text); val rows=JsonArray()
            for ((diagnosticFile,diagnostics) in reporter.diagnosticsByFilePath) {
                check(diagnosticFile==path)
                for(d in diagnostics) {
                    if (!d.isValid || d.severity==Severity.INFO) continue
                    check(rows.size()<256)
                    // K2 can suppress a previous type finding entirely in the presence of competing
                    // import aliases or unresolved receiver types. Unknown errors never establish absence.
                    if (d.severity==Severity.ERROR && d.factoryName !in setOf("RETURN_TYPE_MISMATCH",
                        "INITIALIZER_TYPE_MISMATCH","ASSIGNMENT_TYPE_MISMATCH","ARGUMENT_TYPE_MISMATCH"))
                        partial=true
                    val offset=d.firstRange
                    rows.add(lines.diagnostic(offset.startOffset.toLong(),offset.endOffset.toLong(),
                        if(d.severity==Severity.ERROR) 1 else 2, d.factoryName,d.renderMessage()))
                }
            }
            check(!messages.hasErrors())
            return Peer.Report(rows,partial)
        } finally { Disposer.dispose(disposable) }
    }
}
