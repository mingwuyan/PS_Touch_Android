package dev.tracedraw.app;

import android.content.Context;
import android.graphics.Bitmap;
import com.cyberlink.photodirector.jniproxy.CImageBuffer;
import com.cyberlink.photodirector.jniproxy.ClairObject;
import java.io.File;
import java.io.FileOutputStream;
import java.io.InputStream;
import java.nio.ByteBuffer;

/**
 * PhotoDirector 原版一步到位显著目标分割桥接。
 * 严格照搬 ClairAIDetectHelper.A0() / m.i1() + O0()：
 *   CImageBuffer.CreateBuffer(w,h,4) + AttachAndroidBitmap
 *   → new ClairObject(nativeLibraryDir) → InitSalientObjectDetection
 *   → SetSource(src,w,h,false) → Apply(out,w,h,".../SalientObjSeg.cla")
 *   → CopyToAndroidBitmap(ALPHA_8) → 0..255 软 alpha
 * libclair.so 内部会把 .cla 路径解析为 .clalite 模型文件，并一次完成
 * TFLite 推理 + Resize + RemoveSmallRegion + Dilate/Blur + ResizeByGuidedFeather。
 */
public class ClairBridge {
    private static Context sCtx = null;
    private static String sLibDir = null;
    private static String sModelPath = null;
    private static boolean sLoaded = false;
    private static String sLoadError = null;
    private static String sReport = "";

    public static String getReport() {
        String r = sReport;
        sReport = "";
        return r;
    }

    private static void report(String line) {
        sReport += line + "\n";
        if (sReport.length() > 8000) sReport = sReport.substring(sReport.length() - 8000);
        android.util.Log.i("ClairBridge", line);
    }

    private static String brief(Throwable e) {
        String m = e.getMessage();
        return e.getClass().getSimpleName() + (m == null ? "" : ": " + m);
    }

    public static void setContext(Context ctx) {
        if (ctx == null) return;
        sCtx = ctx.getApplicationContext();
        sLibDir = ctx.getApplicationInfo().nativeLibraryDir;
        if (sLoaded) return;
        String[] names = {"libstdc++.so", "libc++_shared.so", "libCommon.so", "libclair.so", "libUIImageCodec.so"};
        StringBuilder err = new StringBuilder();
        for (String n : names) {
            try {
                System.load(sLibDir + "/" + n);
                report("load " + n + ": OK");
            } catch (Throwable e) {
                report("load " + n + ": FAIL " + brief(e));
                err.append(n).append("[").append(brief(e)).append("] ");
            }
        }
        sLoadError = err.length() == 0 ? null : err.toString();
        sLoaded = true;
    }

    /** 按原版 J0() 把 assets 中的 SalientObjSeg.clalite 拷到私有 SalientObjectModel 目录 */
    private static String ensureModel() throws Exception {
        if (sModelPath != null) return sModelPath;
        File dir = new File(sCtx.getFilesDir(), "SalientObjectModel");
        if (!dir.exists() && !dir.mkdirs()) {
            throw new IllegalStateException("无法创建模型目录 " + dir);
        }
        File lite = new File(dir, "SalientObjSeg.clalite");
        if (!lite.exists() || lite.length() < 1024) {
            InputStream in = sCtx.getAssets().open("SalientObjSeg.clalite");
            try {
                FileOutputStream out = new FileOutputStream(lite);
                try {
                    byte[] buf = new byte[8192];
                    int n;
                    while ((n = in.read(buf)) > 0) out.write(buf, 0, n);
                    out.flush();
                } finally {
                    out.close();
                }
            } finally {
                in.close();
            }
            report("model copied " + lite.length() + " bytes");
        }
        // 原版 n0.i() 传 .cla，libclair.so 内部替换为 clalite 后打开
        sModelPath = new File(dir, "SalientObjSeg.cla").getAbsolutePath();
        return sModelPath;
    }

    /** rgba 为 [w,h] 的 RGBA8888；返回 [w,h] 的 0..255 软 alpha，失败返回 null */
    public static byte[] detect(byte[] rgba, int w, int h) {
        long t0 = System.currentTimeMillis();
        report("detect start " + w + "x" + h + " rgba=" + (rgba == null ? -1 : rgba.length));
        if (sLoadError != null) {
            report("FAIL 预加载: " + sLoadError);
            return null;
        }
        if (sCtx == null || sLibDir == null || rgba == null || rgba.length != w * h * 4 || w <= 0 || h <= 0) {
            report("FAIL 参数错误");
            return null;
        }
        Bitmap rgbBmp = null;
        Bitmap alphaBmp = null;
        CImageBuffer source = null;
        CImageBuffer out = null;
        ClairObject clair = null;
        try {
            String modelPath = ensureModel();
            rgbBmp = Bitmap.createBitmap(w, h, Bitmap.Config.ARGB_8888);
            rgbBmp.copyPixelsFromBuffer(ByteBuffer.wrap(rgba));
            alphaBmp = Bitmap.createBitmap(w, h, Bitmap.Config.ALPHA_8);

            source = new CImageBuffer();
            boolean created = source.n(w, h, 4L);
            boolean attached = source.d(rgbBmp);
            out = new CImageBuffer();
            boolean outCreated = out.n(w, h, 1L);
            report("buffers create=" + created + " attach=" + attached
                    + " out=" + outCreated + " " + (System.currentTimeMillis() - t0) + "ms");

            clair = new ClairObject(sLibDir);
            int rInit = clair.n();
            int rSrc = clair.w(source, w, h, false);
            report("init=" + rInit + " setSource=" + rSrc + " " + (System.currentTimeMillis() - t0) + "ms");
            int rApply = clair.a(out, w, h, modelPath);
            report("apply=" + rApply + " " + (System.currentTimeMillis() - t0) + "ms");
            if (rApply != 0) {
                report("FAIL apply=" + rApply);
                return null;
            }
            boolean copied = out.l(alphaBmp);
            if (!copied) {
                report("FAIL CopyToAndroidAlphaBitmap");
                return null;
            }
            ByteBuffer buf = ByteBuffer.allocate(w * h);
            alphaBmp.copyPixelsToBuffer(buf);
            byte[] alpha = buf.array();
            int sum = 0;
            for (byte b : alpha) sum += b & 0xFF;
            report("OK alpha mean=" + (sum / (double) alpha.length)
                    + " total=" + (System.currentTimeMillis() - t0) + "ms");
            return alpha;
        } catch (Throwable e) {
            report("FAIL EX " + brief(e));
            return null;
        } finally {
            if (clair != null) clair.B();
            if (source != null) source.a();
            if (out != null) out.a();
            if (rgbBmp != null) rgbBmp.recycle();
            if (alphaBmp != null) alphaBmp.recycle();
        }
    }
}
