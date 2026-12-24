package dev.tracedraw.app;

import android.content.Context;
import android.graphics.Bitmap;
import com.cyberlink.photodirector.jniproxy.CommonJNI;
import com.cyberlink.photodirector.jniproxy.UIAthenaJNI;
import java.nio.ByteBuffer;

/**
 * PhotoDirector 原版交互式 GrabCut 抠图引擎桥接。
 * 直接调用 libCommon.so + libUIAthena.so + libathena.so（由 CUIAthena::Load 自动 dlopen），
 * 算法与参数 100% 来自原版，不做任何仿写。
 */
public class AthenaBridge {
    private static String sLibDir = null;
    private static long sImgPtr = 0L;
    private static long sAthenaPtr = 0L;
    private static Bitmap sBitmap = null;

    private static boolean sLoaded = false;
    private static String sLoadError = null;
    private static String sReport = "";

    /** 取走并清空新增的诊断日志，避免 Rust 侧重复写入 */
    public static String getReport() {
        String r = sReport;
        sReport = "";
        return r;
    }

    private static void report(String line) {
        sReport += line + "\n";
        if (sReport.length() > 8000) sReport = sReport.substring(sReport.length() - 8000);
        android.util.Log.i("AthenaBridge", line);
    }

    private static String brief(Throwable e) {
        String m = e.getMessage();
        return e.getClass().getSimpleName() + (m == null ? "" : ": " + m);
    }

    public static void setContext(Context ctx) {
        if (ctx == null) return;
        sLibDir = ctx.getApplicationInfo().nativeLibraryDir;
        if (sLoaded) return;
        // libathena.so 依赖 GNUSTL 的 libstdc++.so，Android 系统不再提供；
        // 且 CUIAthena::Load 会用 nativeLibraryDir + "/libathena.so" 自行 dlopen，
        // 这里先用同一绝对路径预加载，保证其依赖与 dlopen 都能命中。
        report("libDir=" + sLibDir);
        String[] names = {"libstdc++.so", "libathena.so", "libc++_shared.so", "libCommon.so", "libUIAthena.so"};
        StringBuilder err = new StringBuilder();
        for (String n : names) {
            try {
                System.load(sLibDir + "/" + n);
                report("  load " + n + ": OK");
            } catch (Throwable e) {
                android.util.Log.e("AthenaBridge", "load " + n + " failed", e);
                report("  load " + n + ": FAIL " + brief(e));
                err.append(n).append("[").append(brief(e)).append("] ");
            }
        }
        sLoadError = err.length() == 0 ? null : err.toString();
        sLoaded = true;
    }

    /** 成功返回 null；失败返回具体原因，直接显示在 App 界面上 */
    public static String init(byte[] rgba, int w, int h) {
        release();
        report("init start " + w + "x" + h + " rgba=" + (rgba == null ? -1 : rgba.length));
        if (sLoadError != null) {
            report("  FAIL 预加载: " + sLoadError);
            return "加载原生库失败: " + sLoadError;
        }
        if (sLibDir == null || rgba == null || rgba.length != w * h * 4 || w <= 0 || h <= 0) {
            String msg = "参数错误 libDir=" + sLibDir + " len=" + (rgba == null ? -1 : rgba.length)
                    + " " + w + "x" + h;
            report("  FAIL " + msg);
            return msg;
        }
        try {
            Bitmap bmp = Bitmap.createBitmap(w, h, Bitmap.Config.ARGB_8888);
            bmp.copyPixelsFromBuffer(ByteBuffer.wrap(rgba));
            long img = CommonJNI.new_CImageBuffer__SWIG_1();
            if (img == 0L) { report("  FAIL CImageBuffer 创建失败"); return "CImageBuffer 创建失败"; }
            boolean attached = CommonJNI.CImageBuffer_AttachAndroidBitmap(img, null, bmp);
            report("  AttachAndroidBitmap=" + attached + " img=" + img);
            if (!attached) {
                CommonJNI.delete_CImageBuffer(img);
                return "AttachAndroidBitmap 失败";
            }
            long ath = UIAthenaJNI.new_CUIAthena(sLibDir);
            report("  new_CUIAthena=" + ath);
            if (ath == 0L) {
                CommonJNI.CImageBuffer_DetachAndroidBitmap(img, null);
                CommonJNI.delete_CImageBuffer(img);
                return "new_CUIAthena 返回0 (libathena.so 加载失败)";
            }
            boolean inited = UIAthenaJNI.CUIAthena_initialize(ath, null, img, null);
            report("  CUIAthena_initialize=" + inited);
            if (!inited) {
                UIAthenaJNI.delete_CUIAthena(ath);
                CommonJNI.CImageBuffer_DetachAndroidBitmap(img, null);
                CommonJNI.delete_CImageBuffer(img);
                return "CUIAthena_initialize 失败";
            }
            sBitmap = bmp;
            sImgPtr = img;
            sAthenaPtr = ath;
            report("  init OK");
            return null;
        } catch (Throwable e) {
            android.util.Log.e("AthenaBridge", "init failed", e);
            report("  FAIL 异常: " + brief(e));
            release();
            return "异常: " + brief(e);
        }
    }

    /** type: 0=ATN_FOREGROUND(画笔) 1=ATN_BACKGROUND 2=ATN_ERASER(橡皮) */
    public static boolean beginStroke(int type, int radius) {
        if (sAthenaPtr == 0L) return false;
        try {
            boolean ok = UIAthenaJNI.CUIAthena_beginStroke(sAthenaPtr, null, type, radius);
            report("  beginStroke(" + type + "," + radius + ")=" + ok);
            return ok;
        } catch (Throwable e) {
            report("  beginStroke EX " + brief(e));
            android.util.Log.e("AthenaBridge", "beginStroke failed", e);
            return false;
        }
    }

    /** x,y 为 0..1 归一化图像坐标（原版 CUIAthena::addStrokePoint 内部乘 w/h） */
    public static boolean addStrokePoint(float x, float y) {
        if (sAthenaPtr == 0L) return false;
        try {
            return UIAthenaJNI.CUIAthena_addStrokePoint(sAthenaPtr, null, x, y);
        } catch (Throwable e) {
            android.util.Log.e("AthenaBridge", "addStrokePoint failed", e);
            return false;
        }
    }

    public static boolean endStroke() {
        if (sAthenaPtr == 0L) return false;
        try {
            return UIAthenaJNI.CUIAthena_endStroke(sAthenaPtr, null);
        } catch (Throwable e) {
            android.util.Log.e("AthenaBridge", "endStroke failed", e);
            return false;
        }
    }

    public static boolean undo() {
        if (sAthenaPtr == 0L) return false;
        try {
            return UIAthenaJNI.CUIAthena_undo(sAthenaPtr, null);
        } catch (Throwable e) {
            android.util.Log.e("AthenaBridge", "undo failed", e);
            return false;
        }
    }

    public static boolean clearHistory() {
        if (sAthenaPtr == 0L) return false;
        try {
            return UIAthenaJNI.CUIAthena_clearStrokeHistory(sAthenaPtr, null);
        } catch (Throwable e) {
            android.util.Log.e("AthenaBridge", "clearHistory failed", e);
            return false;
        }
    }

    /** 返回 w*h 字节的软 alpha 掩码（0 背景 .. 255 前景） */
    public static byte[] getMask() {
        if (sAthenaPtr == 0L) return null;
        try {
            Object o = UIAthenaJNI.CUIAthena_getMask(sAthenaPtr, null, false);
            if (!(o instanceof ByteBuffer)) {
                report("  getMask: not ByteBuffer (" + (o == null ? "null" : o.getClass().getSimpleName()) + ")");
                return null;
            }
            ByteBuffer bb = (ByteBuffer) o;
            byte[] out = new byte[bb.remaining()];
            bb.get(out);
            report("  getMask len=" + out.length + " first=" + (out.length > 0 ? (out[0] & 0xff) : -1));
            return out;
        } catch (Throwable e) {
            report("  getMask EX " + brief(e));
            android.util.Log.e("AthenaBridge", "getMask failed", e);
            return null;
        }
    }

    public static void release() {
        try {
            if (sAthenaPtr != 0L) {
                UIAthenaJNI.CUIAthena_uninitialize(sAthenaPtr, null);
                UIAthenaJNI.delete_CUIAthena(sAthenaPtr);
            }
        } catch (Throwable e) {
            android.util.Log.w("AthenaBridge", "release athena", e);
        }
        try {
            if (sImgPtr != 0L) {
                CommonJNI.CImageBuffer_DetachAndroidBitmap(sImgPtr, null);
                CommonJNI.delete_CImageBuffer(sImgPtr);
            }
        } catch (Throwable e) {
            android.util.Log.w("AthenaBridge", "release image", e);
        }
        sAthenaPtr = 0L;
        sImgPtr = 0L;
        sBitmap = null;
    }
}
