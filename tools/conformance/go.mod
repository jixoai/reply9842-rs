// Module path is deliberately rooted at github.com/jixoai/reply9842 so that
// `internal/codec` is importable. Go's internal rule allows any package whose
// own path is rooted at the parent of `internal/` to import it; an unrelated
// path such as example.com/tool gets "use of internal package ... not allowed".
//
// replace points at a local checkout of the production Go codec. run.sh
// rewrites this line in a scratch copy when GO_REPO names a different clone,
// so the committed file always describes the default checkout.
module github.com/jixoai/reply9842/conformance

go 1.27.3

require github.com/jixoai/reply9842 v0.0.0

replace github.com/jixoai/reply9842 => /Users/kzf/dev/GitHub/reply9842

require (
	github.com/klauspost/compress v1.20.4 // indirect
	github.com/klauspost/cpuid/v2 v2.0.9 // indirect
	lukechampine.com/blake3 v1.4.1 // indirect
)
