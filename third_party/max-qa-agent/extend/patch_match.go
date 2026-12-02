package extend

import (
	"context"
	"strconv"
	"strings"
)

func decimal(number int) string { return strconv.Itoa(number) }

type fileLine struct {
	text   string
	ending string
}

func fileLines(text string) []fileLine {
	var result []fileLine
	for offset := 0; offset < len(text); {
		next := strings.IndexByte(text[offset:], '\n')
		if next < 0 {
			result = append(result, fileLine{text: text[offset:]})
			break
		}
		next += offset
		end, ending := next, "\n"
		if next > offset && text[next-1] == '\r' {
			end, ending = next-1, "\r\n"
		}
		result = append(result, fileLine{text: text[offset:end], ending: ending})
		offset = next + 1
	}
	return result
}

type patchBudget struct {
	ctx         context.Context
	comparisons int
}

func (b *patchBudget) compare() *ToolError {
	b.comparisons++
	if b.comparisons > 1_000_000 {
		return failure("MATCH_RESOURCE_LIMIT", "Patch matching exceeds 1000000 line comparisons.")
	}
	if b.ctx.Err() != nil {
		return contextError(b.ctx)
	}
	return nil
}

func patchSequence(budget *patchBudget, lines []fileLine, wanted []string, start int, eof bool) (int, *ToolError) {
	comparators := []func(string) string{
		func(value string) string { return value },
		func(value string) string { return strings.TrimRight(value, " \t\r\n") },
		strings.TrimSpace,
		func(value string) string { return normalizedPunctuation(strings.TrimSpace(value)) },
	}
	for _, normalize := range comparators {
		found := -1
		for i := start; i+len(wanted) <= len(lines); i++ {
			if eof && i+len(wanted) != len(lines) {
				continue
			}
			match := true
			for j := range wanted {
				if failed := budget.compare(); failed != nil {
					return -1, failed
				}
				if normalize(lines[i+j].text) != normalize(wanted[j]) {
					match = false
					break
				}
			}
			if match {
				if found >= 0 {
					return -1, failure("AMBIGUOUS_MATCH", "Patch context matches more than one location.")
				}
				found = i
			}
		}
		if found >= 0 {
			return found, nil
		}
	}
	return -1, failure("PATCH_CONTEXT_NOT_FOUND", "Patch context was not found at a unique permitted location.")
}

func normalizedPunctuation(text string) string {
	var out strings.Builder
	for _, r := range text {
		switch r {
		case '\u2018', '\u2019', '\u201a', '\u201b':
			out.WriteByte('\'')
		case '\u201c', '\u201d', '\u201e', '\u201f':
			out.WriteByte('"')
		case '\u2010', '\u2011', '\u2012', '\u2013', '\u2014', '\u2015':
			out.WriteByte('-')
		case '\u2026':
			out.WriteString("...")
		case '\u00a0':
			out.WriteByte(' ')
		default:
			out.WriteRune(r)
		}
	}
	return out.String()
}

type lineReplacement struct {
	start, end int
	lines      []fileLine
}

func applyHunks(ctx context.Context, original []byte, hunks []patchHunk) ([]byte, *ToolError) {
	body, bom := splitBOM(original)
	if strings.Count(string(body), "\n") > 100_000 {
		return nil, failure("MATCH_RESOURCE_LIMIT", "Patch matching exceeds 100000 source lines.")
	}
	lines := fileLines(string(body))
	ending := lineEnding(string(body))
	if ending == "" {
		ending = "\n"
	}
	budget := &patchBudget{ctx: ctx}
	var replacements []lineReplacement
	cursor := 0
	for _, hunk := range hunks {
		if hunk.anchor != "" {
			index, failed := patchSequence(budget, lines, []string{hunk.anchor}, cursor, false)
			if failed != nil {
				return nil, failed
			}
			cursor = index + 1
		}
		var old []string
		for _, change := range hunk.changes {
			if change.marker != '+' {
				old = append(old, change.text)
			}
		}
		start := len(lines)
		if len(old) != 0 {
			index, failed := patchSequence(budget, lines, old, cursor, hunk.eof)
			if failed != nil {
				return nil, failed
			}
			start = index
		} else if hunk.anchor != "" {
			start = cursor
			if hunk.eof && start != len(lines) {
				return nil, failure("PATCH_CONTEXT_NOT_FOUND", "Insertion anchor is not at EOF; refusing to relocate the insertion.")
			}
		} else if !hunk.eof {
			return nil, failure("PATCH_CONTEXT_NOT_FOUND", "Insertion-only hunk requires @@ literalContext, unchanged context lines, or an explicit *** End of File marker.")
		}
		end := start + len(old)
		for _, prior := range replacements {
			if start < prior.end && end > prior.start || start == end && start >= prior.start && start <= prior.end ||
				prior.start == prior.end && prior.start >= start && prior.start <= end {
				return nil, failure("INVALID_PATCH", "Patch hunks overlap or share an insertion point.")
			}
		}
		regionalEnding := ending
		if start == end && start > 0 && lines[start-1].ending != "" {
			regionalEnding = lines[start-1].ending
		}
		for _, line := range lines[start:end] {
			if line.ending != "" {
				regionalEnding = line.ending
				break
			}
		}
		replacement := lineReplacement{start: start, end: end}
		sourceIndex := start
		for _, change := range hunk.changes {
			switch change.marker {
			case ' ':
				replacement.lines = append(replacement.lines, lines[sourceIndex])
				sourceIndex++
			case '-':
				sourceIndex++
			case '+':
				replacement.lines = append(replacement.lines, fileLine{text: change.text, ending: regionalEnding})
			}
		}
		replacements = append(replacements, replacement)
		cursor = end
	}
	// All ranges refer to the original snapshot, so reconstruct without modifying its indexes.
	var out strings.Builder
	position := 0
	for _, replacement := range replacements {
		for _, line := range lines[position:replacement.start] {
			out.WriteString(line.text)
			if line.ending == "" {
				out.WriteString(ending)
			} else {
				out.WriteString(line.ending)
			}
		}
		for _, line := range replacement.lines {
			out.WriteString(line.text)
			if line.ending == "" {
				out.WriteString(ending)
			} else {
				out.WriteString(line.ending)
			}
		}
		position = replacement.end
		if out.Len() > maxFileBytes {
			return nil, failure("RESOURCE_LIMIT", "Patch candidate exceeds 20 MiB.")
		}
	}
	for _, line := range lines[position:] {
		out.WriteString(line.text)
		if line.ending == "" {
			out.WriteString(ending)
		} else {
			out.WriteString(line.ending)
		}
	}
	candidate, candidateBOM := splitBOM([]byte(out.String()))
	candidate = withBOM(candidate, bom || candidateBOM)
	if failed := checkFileSize(candidate); failed != nil {
		return nil, failed
	}
	return candidate, nil
}
