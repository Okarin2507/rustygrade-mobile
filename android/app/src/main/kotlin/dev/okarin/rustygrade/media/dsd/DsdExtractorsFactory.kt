package dev.okarin.rustygrade.media.dsd

import android.net.Uri
import androidx.media3.common.util.UnstableApi
import androidx.media3.extractor.DefaultExtractorsFactory
import androidx.media3.extractor.Extractor
import androidx.media3.extractor.ExtractorsFactory
import androidx.media3.extractor.text.SubtitleParser

/**
 * [base]'s extractors preceded by the DSF and DSDIFF ones. A URI whose path names a `.dsf` / `.dff`
 * file gets only the DSD extractors; content URIs without an extension get everything, the DSD
 * extractors sniffed first (their sniff only peeks 16-32 bytes).
 */
@UnstableApi
class DsdExtractorsFactory(
    private val base: ExtractorsFactory = DefaultExtractorsFactory(),
) : ExtractorsFactory {

    override fun createExtractors(): Array<Extractor> =
        arrayOf(DsfExtractor(), DffExtractor(), *base.createExtractors())

    override fun createExtractors(uri: Uri, responseHeaders: Map<String, List<String>>): Array<Extractor> =
        when (uri.lastPathSegment?.substringAfterLast('.', "")?.lowercase()) {
            "dsf" -> arrayOf(DsfExtractor(), DffExtractor())
            "dff" -> arrayOf(DffExtractor(), DsfExtractor())
            else -> arrayOf(DsfExtractor(), DffExtractor(), *base.createExtractors(uri, responseHeaders))
        }

    override fun setSubtitleParserFactory(subtitleParserFactory: SubtitleParser.Factory): ExtractorsFactory {
        base.setSubtitleParserFactory(subtitleParserFactory)
        return this
    }
}
