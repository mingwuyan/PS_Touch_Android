package com.cyberlink.photodirector.jniproxy;

/** PhotoDirector 原版 ClairObject（libUIImageCodec.so → libclair.so）的显著目标检测封装。 */
public class ClairObject {
    private long ptr;
    private boolean owned;

    public ClairObject(String modelDir) {
        this.ptr = UIImageCodecJNI.new_ClairObject(modelDir);
        this.owned = true;
    }

    public int n() {
        return UIImageCodecJNI.ClairObject_InitSalientObjectDetection(ptr, this);
    }

    public int w(CImageBuffer source, int width, int height, boolean flag) {
        return UIImageCodecJNI.ClairObject_SetSource__SWIG_0(
                ptr, this, CImageBuffer.F(source), source, width, height, flag);
    }

    public int a(CImageBuffer out, int width, int height, String modelPath) {
        return UIImageCodecJNI.ClairObject_Apply__SWIG_2(
                ptr, this, CImageBuffer.F(out), out, width, height, modelPath);
    }

    public synchronized void B() {
        long p = ptr;
        if (p != 0L) {
            if (owned) {
                owned = false;
                UIImageCodecJNI.delete_ClairObject(p);
            }
            ptr = 0L;
        }
    }

    protected void finalize() {
        B();
    }
}
