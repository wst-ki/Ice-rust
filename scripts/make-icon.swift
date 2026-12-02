#!/usr/bin/env swift
import AppKit
import CoreGraphics
import Foundation

guard CommandLine.arguments.count >= 3 else {
    fputs("Usage: make-icon.swift <base_1024.png> <output.iconset_dir> [preview.png]\n", stderr)
    exit(2)
}

let basePath = CommandLine.arguments[1]
let iconsetDir = CommandLine.arguments[2]
let previewPath = CommandLine.arguments.count >= 4 ? CommandLine.arguments[3] : nil

guard let baseImage = NSImage(contentsOfFile: basePath),
      let baseCG = baseImage.cgImage(forProposedRect: nil, context: nil, hints: nil) else {
    fputs("Failed to load base icon at \(basePath)\n", stderr)
    exit(1)
}

let canvasSize = 1024
let colorSpace = CGColorSpaceCreateDeviceRGB()
guard let ctx = CGContext(
    data: nil,
    width: canvasSize,
    height: canvasSize,
    bitsPerComponent: 8,
    bytesPerRow: canvasSize * 4,
    space: colorSpace,
    bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
) else {
    fputs("Failed to create CGContext\n", stderr)
    exit(1)
}

ctx.interpolationQuality = .high
ctx.setAllowsAntialiasing(true)
ctx.setShouldAntialias(true)

// 1. Draw the original Ice 1024x1024 icon
let fullRect = CGRect(x: 0, y: 0, width: canvasSize, height: canvasSize)
ctx.draw(baseCG, in: fullRect)

// 2. Render a bold, crisp Rust-orange "R" centered prominently over the Ice cube
let nsCtx = NSGraphicsContext(cgContext: ctx, flipped: false)
NSGraphicsContext.saveGraphicsState()
NSGraphicsContext.current = nsCtx

let font = NSFont.systemFont(ofSize: 610, weight: .black)
let letter = "R" as NSString
let measureAttrs: [NSAttributedString.Key: Any] = [.font: font]
let textSize = letter.size(withAttributes: measureAttrs)

// Center optically inside the squircle (slightly shifted to sit cleanly over the cube)
let drawOrigin = CGPoint(
    x: (CGFloat(canvasSize) - textSize.width) / 2.0 + 18.0,
    y: (CGFloat(canvasSize) - textSize.height) / 2.0 - 12.0
)

// Soft dark drop shadow so the R pops cleanly off the white ice cube strokes
ctx.saveGState()
ctx.setShadow(
    offset: CGSize(width: 0, height: -18),
    blur: 34,
    color: CGColor(red: 0.04, green: 0.07, blue: 0.18, alpha: 0.72)
)

// Outer deep-navy/white stroke for crisp readability at 16px-32px too
let strokeAttrs: [NSAttributedString.Key: Any] = [
    .font: font,
    .strokeWidth: -8.5,
    .strokeColor: NSColor(calibratedRed: 0.08, green: 0.13, blue: 0.34, alpha: 0.96),
    .foregroundColor: NSColor(calibratedRed: 0.96, green: 0.36, blue: 0.12, alpha: 1.0),
]
letter.draw(at: drawOrigin, withAttributes: strokeAttrs)
ctx.restoreGState()

// Warm Rust orange-vermilion gradient fill clipped to the "R" glyph via CoreText path
let ctFont = font as CTFont
var glyphs = [CGGlyph](repeating: 0, count: 1)
var chars: [UniChar] = [UniChar(("R" as UnicodeScalar).value)]
CTFontGetGlyphsForCharacters(ctFont, &chars, &glyphs, 1)

if let glyphPath = CTFontCreatePathForGlyph(ctFont, glyphs[0], nil) {
    let glyphBounds = glyphPath.boundingBoxOfPath
    let gx = (CGFloat(canvasSize) - glyphBounds.width) / 2.0 - glyphBounds.minX + 16.0
    let gy = (CGFloat(canvasSize) - glyphBounds.height) / 2.0 - glyphBounds.minY - 8.0
    var transform = CGAffineTransform(translationX: gx, y: gy)
    if let positionedPath = glyphPath.copy(using: &transform) {
        // Clear previous temp draw and redraw cleanly from exact glyph vector path!
        ctx.clear(fullRect)
        ctx.draw(baseCG, in: fullRect)

        // Subtle dark outer shadow
        ctx.saveGState()
        ctx.setShadow(
            offset: CGSize(width: 0, height: -20),
            blur: 36,
            color: CGColor(red: 0.03, green: 0.06, blue: 0.16, alpha: 0.78)
        )
        ctx.addPath(positionedPath)
        ctx.setLineWidth(44)
        ctx.setLineJoin(.round)
        ctx.setStrokeColor(CGColor(red: 0.07, green: 0.12, blue: 0.32, alpha: 0.98))
        ctx.strokePath()
        ctx.restoreGState()

        // Crisp inner white rim for high contrast on dark & light backgrounds
        ctx.saveGState()
        ctx.addPath(positionedPath)
        ctx.setLineWidth(16)
        ctx.setLineJoin(.round)
        ctx.setStrokeColor(CGColor(red: 1.0, green: 0.96, blue: 0.92, alpha: 0.95))
        ctx.strokePath()
        ctx.restoreGState()

        // Gradient fill inside the "R"
        ctx.saveGState()
        ctx.addPath(positionedPath)
        ctx.clip()
        let gradColors = [
            CGColor(red: 1.00, green: 0.56, blue: 0.22, alpha: 1.0), // bright warm amber-orange
            CGColor(red: 0.92, green: 0.31, blue: 0.10, alpha: 1.0), // Rust orange-red
            CGColor(red: 0.74, green: 0.18, blue: 0.06, alpha: 1.0), // deep rust
        ] as CFArray
        let locations: [CGFloat] = [0.0, 0.52, 1.0]
        if let grad = CGGradient(colorsSpace: colorSpace, colors: gradColors, locations: locations) {
            let pBounds = positionedPath.boundingBoxOfPath
            ctx.drawLinearGradient(
                grad,
                start: CGPoint(x: pBounds.midX, y: pBounds.maxY),
                end: CGPoint(x: pBounds.midX, y: pBounds.minY),
                options: [.drawsBeforeStartLocation, .drawsAfterEndLocation]
            )
        }
        ctx.restoreGState()
    }
}

NSGraphicsContext.restoreGraphicsState()

guard let finalCG = ctx.makeImage() else {
    fputs("Failed to snapshot final icon CGImage\n", stderr)
    exit(1)
}

let fm = FileManager.default
try? fm.removeItem(atPath: iconsetDir)
try fm.createDirectory(atPath: iconsetDir, withIntermediateDirectories: true)

func writePNG(_ cg: CGImage, size: Int, to path: String) throws {
    guard let subCtx = CGContext(
        data: nil,
        width: size,
        height: size,
        bitsPerComponent: 8,
        bytesPerRow: size * 4,
        space: colorSpace,
        bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
    ) else {
        throw NSError(domain: "icon", code: 1)
    }
    subCtx.interpolationQuality = .high
    subCtx.draw(cg, in: CGRect(x: 0, y: 0, width: size, height: size))
    guard let resized = subCtx.makeImage() else {
        throw NSError(domain: "icon", code: 2)
    }
    let rep = NSBitmapImageRep(cgImage: resized)
    guard let data = rep.representation(using: .png, properties: [:]) else {
        throw NSError(domain: "icon", code: 3)
    }
    try data.write(to: URL(fileURLWithPath: path))
}

let specs: [(String, Int)] = [
    ("icon_16x16.png", 16),
    ("icon_16x16@2x.png", 32),
    ("icon_32x32.png", 32),
    ("icon_32x32@2x.png", 64),
    ("icon_128x128.png", 128),
    ("icon_128x128@2x.png", 256),
    ("icon_256x256.png", 256),
    ("icon_256x256@2x.png", 512),
    ("icon_512x512.png", 512),
    ("icon_512x512@2x.png", 1024),
]

for (name, sz) in specs {
    try writePNG(finalCG, size: sz, to: "\(iconsetDir)/\(name)")
}

if let previewPath {
    try writePNG(finalCG, size: 512, to: previewPath)
}

print("Generated iconset at \(iconsetDir)")
