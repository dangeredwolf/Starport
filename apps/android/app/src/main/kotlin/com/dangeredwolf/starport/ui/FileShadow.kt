package com.dangeredwolf.starport.ui

import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.Point
import android.graphics.RectF
import android.text.TextPaint
import android.text.TextUtils
import android.view.View
import androidx.core.content.ContextCompat
import com.dangeredwolf.starport.R
import com.dangeredwolf.starport.model.FileItem
import com.dangeredwolf.starport.model.FileKinds
import com.dangeredwolf.starport.model.localizedCount

class FileShadow(view: View, private val items: List<FileItem>) : View.DragShadowBuilder(view) {
    private val context = view.context
    private val unit = context.resources.displayMetrics.density
    private val text = items.singleOrNull()?.name ?: localizedCount(R.plurals.items, items.size.toLong())
    private val back = Paint(Paint.ANTI_ALIAS_FLAG).apply { color = context.getColor(R.color.icon_background) }
    private val front = TextPaint(Paint.ANTI_ALIAS_FLAG).apply {
        color = Color.WHITE
        textSize = 15 * unit
    }
    private val label = TextUtils.ellipsize(text, front, 180 * unit, TextUtils.TruncateAt.MIDDLE).toString()
    private val width = 60 * unit + front.measureText(label)
    private val height = 48 * unit

    override fun onProvideShadowMetrics(size: Point, touch: Point) {
        size.set(width.toInt(), height.toInt())
        // Above the finger, which would hide it otherwise.
        touch.set((width / 2).toInt(), (height * 1.2f).toInt())
    }

    override fun onDrawShadow(canvas: Canvas) {
        canvas.drawRoundRect(RectF(0f, 0f, width, height), height / 2, height / 2, back)
        ContextCompat.getDrawable(context, FileKinds.look(items[0]).icon)?.apply {
            setTint(Color.WHITE)
            setBounds((16 * unit).toInt(), (12 * unit).toInt(), (40 * unit).toInt(), (36 * unit).toInt())
            draw(canvas)
        }
        canvas.drawText(label, 48 * unit, height / 2 - (front.ascent() + front.descent()) / 2, front)
    }
}
